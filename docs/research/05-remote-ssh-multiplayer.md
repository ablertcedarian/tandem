# 05 - Remote access, SSH, relay, devices, pairing, guests and multiplayer

Status: research + design proposal, 2026-12-03.
Reference: T3 Code at `/home/user/ref/t3code` (HEAD `7b7ca65f`). All paths below without a leading `/`
are relative to that checkout. Claims about T3 come from reading the code; where a statement is
from docs only it is marked "(doc)". Statements about third-party products (Cloud Run, Noise, OpenSSH,
Zed) are from general knowledge and are marked "(verify)" where a number matters.

Audience: whoever implements `tandemd` (Rust) and the Solid/Tauri clients. Read section 1 for what
T3 does and why, section 2 for the decisions for tandem, section 3 for the pitfall checklist.

---

## 0. TL;DR

T3 Code:

- **Every route is "HTTP + WebSocket to the server's loopback port".** SSH, LAN, Tailscale and
  T3 Connect differ only in how a client reaches `127.0.0.1:<port>` on the host
  (`docs/internals/05_remote.md`). Auth is always the environment's own (scoped sessions, pairing
  codes, DPoP), never the transport's.
- **SSH = system `ssh` subprocess + a ~900-line POSIX shell launcher + `ssh -N -L` local port
  forward.** The desktop downloads a ~70 MB release archive onto the remote, starts
  `t3 serve --host 127.0.0.1 --port 3773..3972` with `nohup`, forwards a random local port to it, then
  runs `t3 auth pairing create` over ssh to get a one-time credential that the client exchanges for a
  session over the forward (`packages/ssh/src/tunnel.ts`, `packages/ssh/src/command.ts`).
- **"Relay" (T3 Connect) is not a relay.** A Cloudflare Worker control plane (Clerk accounts,
  Postgres) provisions a **Cloudflare Tunnel** per environment; the host runs `cloudflared`, which
  dials out. Data goes client -> Cloudflare edge (TLS terminates there) -> cloudflared -> loopback.
  **There is no end-to-end encryption**; T3's own doc says confidentiality is "the TLS of each
  network hop" (`docs/internals/06_t3-connect.md`, `apps/server/src/cloud/ManagedEndpointRuntime.ts`).
- **Guest links** are one-thread, one-browser, 24 h HMAC invite links; guests read a filtered stream
  and their messages wait for the owner to press Send (`apps/server/src/guest/GuestShareService.ts`,
  `apps/server/src/orchestration-v2/GuestShareDecider.ts`).
- **There is no multiplayer.** Several devices of one owner can share a session; a feature request to
  show which person sent a message (#31978) exists. Scopes are environment-wide; there is no per-thread
  ACL except the guest special case.

Tandem (recommendation, details in section 2):

1. **One transport-agnostic, multiplexed, framed protocol** between client core (Rust, shared by
   Tauri desktop/mobile and compiled to WASM for web guests) and `tandemd`. It runs over: (a) the stdio
   of an `ssh` process, (b) a Noise-encrypted stream tunneled through the relay WebSocket, (c) a local
   unix socket. No HTTP server on the devbox, no open ports.
2. **SSH: system OpenSSH subprocess with a tandem-owned ControlMaster** (reusing the user's live
   master when one exists), not embedded `russh`. `ssh host -- ~/.tandem/bin/tandemd attach --stdio`
   is the data channel; `attach` is a thin proxy to the long-lived daemon's unix socket (peer-uid
   check = owner). Static musl binaries, installed/updated by a short bootstrap script, uploaded
   through the SSH channel when the devbox cannot download. Previews forwarded as protocol channels.
3. **Relay on Cloud Run as a dumb ciphertext pipe.** Daemon dials out (`wss`), authenticates with its
   Ed25519 identity; clients present a daemon-signed route grant. Inside the pipe, client and daemon
   run `Noise_IK_25519_ChaChaPoly_BLAKE2s` (first contact `Noise_IKpsk2` with the QR/invite secret as
   PSK). Relay sees only daemon ids, sizes and timing. No accounts in the relay at all.
4. **Multiplayer as a first-class model:** principals (owner / device / member / guest), per-session
   roles (owner, collaborator, viewer), daemon-sequenced session log with actor attribution on every
   event, first-responder-wins approvals with per-category permission, owner-only for shell/exec
   approvals and anything touching credentials, agents always run as the owner with the owner's
   accounts.

---

## 1. What T3 Code does (findings)

### 1.1 Environment authentication

Source: `docs/internals/04_environment-auth.md`, `packages/contracts/src/auth.ts`,
`apps/server/src/auth/*`.

- **Auth policies.** `ServerAuthPolicy = desktop-managed-local | loopback-browser |
  remote-reachable | unsafe-no-auth`; bootstrap methods `desktop-bootstrap | one-time-token`; session
  methods `browser-session-cookie | bearer-access-token | dpop-access-token`
  (`packages/contracts/src/auth.ts:13-29`).
- **Scopes (18).** `orchestration:read|operate`, `settings:write`, `providers:manage`,
  `environment:maintain`, `preview:operate`, `diagnostics:read`, `terminal:read|operate`,
  `filesystem:read|write`, `source-control:write`, `access:read|write`, `relay:read|write|configure`
  (`packages/contracts/src/auth.ts:31-72`). Standard client grant = all but `relay:configure`
  (`:157-179`). Rationale (doc): `terminal:operate`/`orchestration:operate` already confer OS-user
  execution, so withholding access-management scopes from the default grant "would not be a real
  boundary" (`04_environment-auth.md`, "Why the default grant includes management scopes").
- **Narrowing-only delegation.** Exchanging a bootstrap credential can narrow, never widen; anything
  that returns a credential requires `access:write` plus every scope it carries (doc, "Scoped sessions
  and delegation"). Token exchange intersects requested scopes with the grant and drops unknown names;
  stored grants are never expanded when scopes split (`legacyParents` in
  `packages/contracts/src/auth.ts:100-112` is client-side only).
- **Per-RPC authorization.** The WebSocket handshake grants nothing by itself; every RPC has a
  required scope in `RPC_REQUIRED_SCOPES` (`apps/server/src/auth/RpcAuthorization.ts:39+`) installed
  per connection via `RpcAuthorization.layer(session.scopes, ...)` (`apps/server/src/ws.ts:4053`).
- **Pairing codes.** 12 chars from `23456789ABCDEFGHJKLMNPQRSTUVWXYZ` (60 bits), rejection-sampled
  (`packages/contracts/src/auth.ts:293-294`, `apps/server/src/auth/PairingGrantStore.ts:347-381`).
  One-time token TTL 5 min; desktop bootstrap 24 h (`PairingGrantStore.ts:326,344`). Raw credential is
  returned only on creation; listings show metadata only (doc).
- **Sessions.** HMAC-signed `payload.signature` tokens with a server signing key
  (`server-signing-key`), 30-day TTL, 5-min WebSocket tokens (`apps/server/src/auth/SessionStore.ts:491-493,710-725`).
  Unused for 30 days -> re-pair (doc, `docs/user/remote-access.md`).
- **DPoP.** ES256 proofs; `jti` consumed to block replay; invalid proof must fail, never fall back to
  bearer (`apps/server/src/auth/dpop.ts`, doc). Mobile stores the DPoP private JWK in
  `expo-secure-store` (`apps/mobile/src/features/cloud/dpop.ts:72-80`).
- **WebSocket tickets.** Bearer/DPoP clients mint short-lived tickets over HTTP so long-lived tokens
  never appear in socket URLs; the RPC ticket is proof-key bound and its jti consumed
  (`apps/server/src/auth/EnvironmentAuth.ts:1553-1610`).
- **Revocation is live.** The socket handler races the RPC server against
  `sessions.awaitInvalidation(sessionId, proofKeyThumbprint)` so revoking a session closes its open
  socket immediately (`apps/server/src/ws.ts:4150-4160`).
- **Endpoints.** `/.well-known/t3/environment` (descriptor), `/api/auth/session`,
  `/api/auth/browser-session`, `/oauth/token` (RFC 8693 token exchange,
  `urn:t3:params:oauth:token-type:environment-bootstrap`), `/api/auth/websocket-ticket[/:use]`,
  `/api/auth/pairing-token`, revoke routes, `/ws` (`packages/contracts/src/environmentHttp.ts:589-680`,
  `packages/contracts/src/auth.ts:181-185`).
- **Protocol version gate.** `/ws` answers 426 with `orchestration_protocol_incompatible` when the
  client's protocol version is incompatible (`apps/server/src/ws.ts:4016-4026`). Remote servers outlive
  client releases; clients negotiate capabilities rather than assume version parity (doc, `05_remote.md`).
- **Transport hygiene pitfalls they encoded:**
  - Server sends `{"_tag":"Pong"}` every 20 s because reverse proxies kill sockets after 60 s idle
    (`apps/server/src/socketHeartbeat.ts:5-10`).
  - Large frames starve liveness on slow links: frames are split into 48 KiB parts prefixed with
    `\u001e`, because "at 4,000 bytes/s each part takes about 12 seconds, leaving margin before the
    client's 15-second liveness timeout" (`packages/shared/src/socketFrameParts.ts:8-17`). Opt-in via
    `?frameParts` so old clients keep working.
  - Effect's WS writer does not apply backpressure, so the preview tunnel waits on the TCP socket's
    `drain` above 1 MiB (`apps/server/src/preview/PreviewTunnel.ts` `SEND_HIGH_WATER_BYTES`).

### 1.2 Pairing flows (all of them)

| Flow | How | Source |
|---|---|---|
| LAN / Tailscale | `t3 pair` prints QR / URL `https://host#token=<code>`; mobile parses fragment or `?token`, or `t3code://pair?pairingUrl=...` | `apps/mobile/src/features/connection/pairing.ts:33-95`, `docs/user/remote-access.md` |
| Hosted web | backend target in query, secret in **URL fragment** so it never reaches the hosted origin; stripped from history | `docs/internals/05_remote.md` ("Hosted web is a client"), `apps/web/src/hostedPairing.ts` |
| SSH | desktop runs `t3 auth pairing create --json` on the remote over ssh, gets `{credential}`, exchanges it through the forwarded port | `packages/ssh/src/tunnel.ts:1083-1095,1320-1372,2283-2297` |
| T3 Connect | client signs in with Clerk, gets relay DPoP token; relay asks the environment to mint a one-time bootstrap credential **bound to the client's DPoP key**; client redeems directly with environment | `docs/internals/06_t3-connect.md` |
| Connect device approval (opt-in) | untrusted DPoP key mints a credential that cannot be spent until an `access:write` holder approves a short code (10 min) | `06_t3-connect.md`, `docs/user/remote-access.md`, `PairingGrantStore.ts:337-342` |

Observation for tandem: SSH pairing in T3 is ceremony caused by having an HTTP server - the user
already proved they are the OS user by logging in over SSH. With stdio transport this disappears.

### 1.3 SSH environments

Source: `packages/ssh/src/{command,tunnel,auth,config}.ts`, `apps/desktop/src/ssh/*`,
`docs/user/remote-access.md` "Desktop-managed SSH".

- **System `ssh`, always.** `ssh` / `ssh.exe` spawned directly, never via a shell
  (`command.ts:19-27`). No SSH library anywhere (`packages/ssh/package.json` deps are only
  contracts/shared/effect).
- **Target resolution with `ssh -G <alias>`**, parsing `hostname`, `user`, `port`, `controlpath`
  (`command.ts:46-78,395-435`). Connection key = `alias\0hostname\0user\0port`, state key = first 16
  hex of its SHA-256 (`command.ts:80-92`).
- **Base args:** `BatchMode=yes|no`, `ConnectTimeout=10`, `RemoteCommand=none`, `RequestTTY=no`
  (so a host alias's RemoteCommand/RequestTTY cannot hijack the session), `ServerAliveInterval=15`,
  `ServerAliveCountMax=3` (`command.ts:113-130,247-254`).
- **Remote login shell.** Commands run through `sh -c 'case ${SHELL##*/} in bash|zsh|ksh|fish|nu)
  exec "$SHELL" -l -c "exec sh -s" ;; *) exec sh -l -s ;; esac'` with the script on stdin, so the
  user's login profile sets PATH (`tunnel.ts:1246-1254`). Provider CLIs must be on a non-interactive
  login shell's PATH (doc).
- **Install.** Runner script downloads `t3-<ver>-<platform>.tar.gz` + `SHA256SUMS` via curl/wget
  into `~/.t3/runtime/versions/<ver>` with a noclobber lock file, verifies checksum, runs
  `t3 --version` to prove libc/arch before marking `.install-complete`, then atomic `mv`
  (`tunnel.ts:472-590`). Supported: darwin-arm64, linux-arm64, linux-x64; a matching system `t3` on
  PATH is preferred to support musl (`tunnel.ts:487-495,535-541`). Dev mode runs a Node script instead
  and contains a large Node-version-manager discovery script (nvm, fnm, volta, asdf, mise, nodenv)
  (`tunnel.ts:383-470`).
- **Launch.** ~480-line shell launcher (`REMOTE_LAUNCH_SCRIPT`, `tunnel.ts:615-1081`): per-target state
  dir `~/.t3/ssh-launch/<stateKey>/{port,pid,managed,launcher,server.log,run-t3.sh}` (chmod 700), a
  home-wide launch lock with stale-lock recovery, adoption of an already-running server via
  `server-runtime.json`, SQLite-lock probing to detect a boot service owning the home, port pick
  (3773 + up to 200), `nohup env T3CODE_NO_BROWSER=1 run-t3.sh serve --host 127.0.0.1 --port N`,
  readiness wait, output `{"remotePort":N,"serverKind":"managed"|"external"}`.
  Most of that complexity exists because several desktops, aliases, a boot service and updates can
  race over one home with PID files (`kill -0` + `ps` heuristics, zombie detection, launcher ids).
- **Ownership rule:** stop the remote server on disconnect only if this launcher started it; a server
  discovered already running must survive (`docs/internals/05_remote.md`, `REMOTE_STOP_SCRIPT`
  `tunnel.ts:1097-1130`).
- **Tunnel.** `ssh -o ExitOnForwardFailure=yes -o ControlMaster=no -o ControlPath=none -n -N
  -L <local>:127.0.0.1:<remote> host`, readiness by polling for the local listener every 100 ms up to
  90 s (`tunnel.ts:1497-1580`). If auth fails and the user has a live ControlMaster
  (`ssh -O check`), forward through it with `-O`-style mux client holding `cat >/dev/null` open on
  stdin, and `-O cancel` the forward on close (`tunnel.ts:1586-1650,2043-2066`; fix for #30605, Duo).
  `-F none -o ProxyCommand=false` on mux commands keeps the user's configured forwards out and fails
  closed when the master is gone (`command.ts:132-136`).
- **Passwords.** In-app prompt; password cached and replayed to a re-run ssh through an
  `SSH_ASKPASS` script that echoes env var `T3_SSH_AUTH_SECRET`, with `SSH_ASKPASS_REQUIRE=force`
  (`packages/ssh/src/auth.ts:80-92,240-262`). Host keys are never answered by the app; on
  "Host key verification failed" it tells the user the exact `ssh` command to run in a terminal
  (`command.ts:183-207`).
- **Error output redaction** of `token|credential|pairingToken|access_token` JSON fields before
  logging (`command.ts:163-174`).

SSH issues T3 hit (from `gh search issues --repo pingdotgg/t3code`):

| Issue | Lesson |
|---|---|
| #11872 (open) | Managed server inherits the launching session's forwarded `SSH_AUTH_SOCK`, which disappears when the session ends -> git push fails later. |
| #11287 (open) | Reconnect loop opened ~3 new SSH sessions every 40 s and tripped `ufw limit` on port 22, locking the user out of SSH entirely. |
| #39798 | One 5 s readiness-probe miss tore down a working tunnel and relaunched; a slow-but-alive server caused reconnect loops. |
| #33531 | Readiness 20 s too short when unreachable addresses delay ssh (ConnectTimeout per address). |
| #35345 (open) | Hard-coded `ConnectTimeout=10` breaks SSO-backed SSH (NetBird) that needs longer interactive login. |
| #30605 | Tunnel forced `ControlPath=none`, so Duo/OTP hosts failed even though the user had a signed-in master. |
| #28860 | Orphaned `ssh -N -L` processes (PPID 1) after desktop restart. |
| #45518 (open) | Pairing against an older external server fails - version skew between client and remote. |
| #15616 | Nightly retried unreachable SSH hosts ~3x harder than Alpha. |

### 1.4 T3 Connect ("relay")

Source: `docs/internals/06_t3-connect.md`, `infra/relay/README.md`, `infra/relay/src/**`,
`apps/server/src/cloud/{CloudLink,ManagedEndpointRuntime}.ts`.

- **Topology.** Relay = Cloudflare Worker + queues + Durable Objects + PlanetScale Postgres
  (`infra/relay/README.md`). Accounts via Clerk. It provisions one **Cloudflare Tunnel** per linked
  environment (`infra/relay/src/environments/ManagedEndpointProvider.ts`) and hostnames
  `prod-<digest>.<zone>`. The host runs `cloudflared tunnel --no-autoupdate --metrics 127.0.0.1:0
  [--protocol http2] run` with `TUNNEL_TOKEN` and `TUNNEL_POST_QUANTUM=true`
  (`ManagedEndpointRuntime.ts:790-817`). So **the host dials out**, but via cloudflared, not via T3's
  own protocol.
- **Data path.** "Regular HTTP and WebSocket traffic goes directly from clients to the environment's
  tunnel hostname - the relay Worker is not in the data path" (`06_t3-connect.md`). TLS terminates at
  Cloudflare's edge; "Connect has no key exchange of its own. Confidentiality is the TLS of each network
  hop" (`06_t3-connect.md`, "Key agreement is delegated"). **Not E2E.** Cloudflare can read all traffic.
- **Trust.** Relay is a "trusted broker": it asks the environment to mint DPoP-bound bootstrap
  credentials; relay JWTs are Ed25519 (`packages/shared/src/relayJwt.ts`); environment responses are
  signed and bound to nonce + client proof key; replay-guarded relay proofs
  (`06_t3-connect.md`). "DPoP protects an honest exchange, not a compromised relay signing key" - the
  opt-in device approval shifts trust from the relay to approved key thumbprints.
- **Anti-hijack/SSRF:** tunnels expose only the server's own loopback origin; relay refuses to relink
  an active environment id under a different key; never follows redirects (`06_t3-connect.md`).
- **Notifications.** The server publishes agent activity (redacted, details capped at 160 chars,
  failure text replaced with "The agent run failed.") to the relay, which sends APNs/FCM/Live Activity
  (`apps/server/src/relay/AgentAwarenessRelay.ts:207-211`, `infra/relay/src/agentActivity/*`).
  Retries 1-16 s then every 60 s for terminal states.
- **Webhooks** are the one forwarded path (`infra/relay/src/hooks/HookForwarder.ts`), with optional
  offline holding in a per-link Durable Object.
- **Operational pain from cloudflared** encoded in `ManagedEndpointRuntime.ts:105-150`: new tunnels fail
  auth briefly while tokens propagate; cloudflared resolves edges only at startup and keeps dialing
  stale addresses after network change (30 s readiness checks, restart after 6 failures); QUIC stalls
  -> HTTP/2 fallback remembered 24 h; cloudflared on a dead HTTP/2 socket ignores SIGTERM (force kill
  after 5 s); crash loop respawned ~100/s until backoff added.
- **Open issues:** #48204 "Tunnel not found" then recovery fails; #25628 hostname NXDOMAIN while
  tunnel connected; #31468 VPN under live tunnel -> requests time out; #45133 iOS uploads crawl at
  10-30 KB/s over relay; #46898/#42364 relay persistence/authorization failures. Lesson: a third-party
  tunnel + DNS provisioning + account system is a lot of moving parts for a personal tool.

### 1.5 Guest links

Source: `docs/user/guest-links.md`, `apps/server/src/guest/*`,
`apps/server/src/orchestration-v2/GuestShareDecider.ts`, `packages/contracts/src/guestShare.ts`.

- **Token format.** Invite = `<shareId>.<sig>` where `shareId` = 16 random bytes b64url and `sig` = HMAC
  (`guest-share-signing-key`) of `guest-invite:<shareId>` truncated to 16 bytes; URL
  `https://<connect-host>/guest#<invite>` (fragment) (`GuestShareService.ts:70-73,224-245,388-410`).
  Session token = signed claims `{kind:"session", threadId, shareId}`. Nothing secret is stored: closing
  or replacing the share in the thread projection revokes every token (`:236-240`).
- **Not sessions.** Guest tokens are never `SessionStore` rows, so no RPC/WS/MCP route accepts them
  (`04_environment-auth.md` "Guest links are not sessions"). Guest routes live under `/api/guest/*`
  (`packages/contracts/src/guestShare.ts:119-148`).
- **Authorization on every request** checks: sharing enabled, share id matches, thread not
  archived/deleted, not expired (24 h, `GUEST_SHARE_TTL_MS`), guest has redeemed (name set), and **the
  Connect hostname still equals the share's host** (never trust the `Host` header)
  (`GuestShareService.ts:299-330`). Open streams re-check every 30 s (`:79`).
- **One person.** Redeem once (orchestrator serializes commands so a link redeems once,
  `GuestShareDecider.ts` "decideGuestShareCommand"); "works in one browser" (doc).
- **Guest can:** read messages, files, replies, images, reasoning, plans, command output; send
  messages (<= 4,000 chars, name <= 40, max 3 pending, 4 files/10 MB per message, 20 MB pending)
  (`guestShare.ts:18-28`). **Cannot:** diffs (file_change items stripped of `diffStr/oldStr/newStr`,
  `GuestShareService.ts:213-219`), file browser, model switching, forking, reverting, answering
  approvals/questions (doc).
- **Owner approval for every guest message.** Guest messages are `pending` until the owner clicks
  Send (runs as a normal turn in the thread's current permission mode) or Dismiss
  (`GuestShareDecider.ts`, doc). When sent, the user message carries
  `GuestMessageAttribution {guestMessageId, name, text, shareId}` and the text the agent reads keeps
  "the attributed form" (`packages/contracts/src/composerContext.ts:305-316`).
- **Visibility caveat** (doc): "Anything the agent printed is visible - only share threads you're
  comfortable exposing." No secret redaction.

### 1.6 Devices, multi-device and "multiplayer"

- "Devices" in T3 docs are **iOS simulators / Android emulators** streamed into a thread
  (`docs/user/devices.md`, `apps/server/src/device/*`), not client devices. Client devices are
  "authorized clients" (sessions) listed in Settings -> Sharing & access.
- Multiple clients connect to one environment and see the same threads; there is no per-user identity
  beyond a session label (`AuthClientMetadata.label`, referenced in #31978). Issue #31978 ("show sender
  device on messages for team AI / multiplayer conversations") shows people already use T3 as a shared
  workspace by pairing teammates' devices with full scopes - i.e. full OS-user execution for the guest.
- **Peer links** (environment-to-environment, `apps/server/src/peer/*`, `docs/internals/05_remote.md`):
  one environment signs in to another's `/mcp` as an OAuth client; mode ceilings only narrow
  (`T3-Mode-Limit` header); non-full-access links fenced by an immutable `linkOrigin` stamp; idempotency
  keys namespaced. Useful pattern for "agent on box A delegates to box B" later, not for v1.

### 1.7 Desktop handling of a devbox, previews

- Desktop can run with **no local server** and drive only remote hosts ("Desktop app as a remote only",
  `docs/user/remote-access.md`).
- Multiple routes per environment (LAN, Tailscale, SSH, Connect) with priority and automatic switching
  back to better routes (doc; `packages/client-runtime/src/connection/supervisor.ts:82-91`: check
  better route every 60 s, cooldown 5 min after a failed better route, dead-route backoff to 30 min).
- **Preview tunnel.** Desktop webviews for remote environments keep `localhost` URLs; Chromium is given
  a fixed SOCKS5 proxy for loopback only (PAC is ignored for loopback), each TCP connection becomes one
  WebSocket to `/api/preview/tunnel` carrying raw bytes, never falling back to the local machine
  (`docs/internals/05_remote.md`, `apps/server/src/preview/PreviewTunnel.ts:1-3,103-119`). The server
  refuses the port it is served on ("would hand the page an unauthenticated loopback client"), dials
  `127.0.0.1` then `::1`, 5 s connect timeout. Local listeners only accept connections owned by the
  current OS user (`/proc/net/tcp` on Linux, `lsof` on macOS). Manual "Forwarded ports" also exist.
- **Client connection supervisor** (`packages/client-runtime/src/connection/supervisor.ts:51-93`):
  sole owner of retries; jittered capped exponential backoff 1 s -> 5 min, reset after 30 s up;
  establishment timeout 15 s; probe on foreground/network-change instead of blindly reconnecting ("OS
  offline reports are often wrong"); after long suspension probe with 1.5 s timeout and replace;
  remote socket considered silent after 2.5 s with a pending request. Never auto-replays mutations on
  reconnect - idempotency belongs to each operation (`docs/internals/09_connection-runtime.md`).
  Cached projections stay readable offline but must not imply liveness.

### 1.8 Tailscale and background service

- `packages/tailscale/src/tailscale.ts` wraps `tailscale serve --https=443` so a host gets a tailnet
  HTTPS endpoint; auth remains the environment's (doc, `05_remote.md`).
- Background service: systemd user unit with lingering on Linux, LaunchAgent on macOS, Task Scheduler on
  Windows; `service.env` for env; binds localhost by default; `t3 service protect` adjusts OOM scores
  so agents die before the server (`docs/user/background-service.md`).

---

## 2. Recommendation for tandem

### 2.1 Architecture

```
 Mac (Tauri desktop)                     devbox (Linux)
 ┌──────────────────────┐   ssh stdio    ┌────────────────────────────────────────┐
 │ Solid UI             │ ═════════════> │ tandemd attach --stdio  (per connect)  │
 │ client-core (Rust)   │  (ControlMaster│   │ unix socket, SO_PEERCRED uid check  │
 │  - mux, sessions     │   reused)      │   v                                    │
 │  - ssh supervisor    │                │ tandemd (long-lived, systemd --user)   │
 │  - port forwards     │                │   sessions, agents, worktrees, PTYs,   │
 └──────────────────────┘                │   MCP, accounts, multiplayer ACL       │
                                         │   relay link: outbound wss ──────────┐ │
 Phone (Tauri iOS/Android)               └──────────────────────────────────────┼─┘
 Guest browser (web, client-core WASM)                                          │
        │ wss + Noise_IK (E2E)        ┌──────────────────────────────┐          │
        └───────────────────────────> │ relay (Cloud Run, Rust/axum) │ <────────┘
                                      │ pipes opaque frames by       │  wss, Ed25519 auth
                                      │ daemon_id/conn_id; push      │
                                      └──────────────────────────────┘
```

Principles carried over from T3 (they are right):

- Auth belongs to the daemon, never to the transport or relay (T3 `05_remote.md`, `06_t3-connect.md`).
- Narrowing-only delegation; per-request authorization, not per-connection
  (`RpcAuthorization.ts`).
- Live revocation closes open connections (`ws.ts:4150-4160`).
- Secrets only in URL fragments; never in logs; redact credential-shaped fields in diagnostics
  (`hostedPairing.ts`, `command.ts:163-174`).
- One retry owner per connection; probe before replacing; never auto-replay mutations
  (`09_connection-runtime.md`).
- Version skew is normal: capability negotiation in the handshake (`ws.ts:4016-4026`).

Where tandem deliberately diverges:

| T3 | tandem | Why |
|---|---|---|
| HTTP+WS server on loopback port, reached by port forward / tunnel | No listening port by default. Protocol over ssh stdio, unix socket, or relay pipe | No pairing ceremony over SSH, no port scanning, no local port collisions, nothing to expose |
| `cloudflared` + Cloudflare edge, TLS-terminating | Own relay, Noise E2E inside | Requirement: relay sees only ciphertext; fewer third parties; no DNS/tunnel provisioning |
| Clerk accounts in the relay | No accounts. Daemon identity keys + daemon-signed route grants | Personal/private tool; relay can be stateless |
| PID files + shell launcher (~480 lines) | `flock` single-instance lock + systemd user unit + tiny bootstrap | Most of T3's launcher handles races that a kernel lock removes |
| Environment-wide scopes, guests special-cased | Principals x per-session roles x action categories | Multiplayer is a goal |
| Password replay via env var to askpass | askpass helper talks to the app over a private unix socket per prompt | No secret in env; works for multi-step OTP prompts |

### 2.2 The wire: one framed, multiplexed protocol for every transport

All transports carry the same byte stream after the transport-specific preamble. Define it once in a
Rust crate (`tandem-proto`) used by `tandemd`, the Tauri client core, and a WASM build for web guests.

**Layering**

```
L3  application messages  (RPC request/response, subscriptions, events)   - encoding: see protocol doc
L2  mux frames            (channels with flow control and priority)
L1  session security      (none over ssh/unix; Noise transport over relay)
L0  byte stream           (ssh stdio | unix socket | relay WebSocket binary messages)
```

**L2 frame** (little-endian, max 64 KiB payload; larger messages are split by the sender and
re-assembled by the receiver - T3 needed 48 KiB parts for exactly this reason,
`socketFrameParts.ts:8-17`):

```
u32  len          // bytes after this field
u8   type         // 0x01 DATA 0x02 OPEN 0x03 OPEN_ACK 0x04 CLOSE 0x05 WINDOW 0x06 PING 0x07 PONG 0x08 GOAWAY
u8   flags        // bit0 FIN (last fragment of an L3 message), bit1 RST
u32  channel_id   // 0 = control channel; client-opened odd, daemon-opened even
...  payload
```

- Channel 0 = control/RPC. Additional channels for: event subscriptions per session, PTY streams,
  file/attachment uploads (chunked, never base64 in JSON - cf. T3 #45133 slow uploads), TCP port
  forwards, log tails.
- **Flow control** per channel (`WINDOW` credits, initial 256 KiB) so a flooding terminal or a 50 MB
  upload cannot starve chat or approvals. Scheduler priority: control > approvals/events > PTY > bulk.
- **PING/PONG** every 10 s on idle; liveness timeout 30 s on ssh/unix, 25 s through relay (Cloud Run
  and other proxies drop idle sockets; T3 sends a heartbeat every 20 s for the same reason,
  `socketHeartbeat.ts:5-10`).
- **Handshake** on channel 0: `Hello {proto_min, proto_max, client_version, capabilities[],
  principal_hint, resume?: {client_instance_id, session_cursors}}` -> `Welcome {proto, daemon_version,
  daemon_id, capabilities[], principal, roles}`. Incompatible -> `GOAWAY {code:"upgrade_required",
  min_client}` (T3's 426 equivalent).
- **Resume.** Every session's event log has a monotonically increasing `seq`. Subscriptions take
  `from_seq`; the daemon replays from its store. Mutations carry a client-generated `op_id` (UUIDv7) and
  the daemon dedups per principal for 24 h, so a client may safely re-send after reconnect when it did not
  get the ack. Never auto-replay without the op_id (T3 rule).

Implementation note: you could use `yamux` or QUIC streams instead of a hand-rolled mux; a small custom
mux is ~600 lines in Rust, has no surprises over a WebSocket message boundary, and is easy to mirror in
WASM. Recommend custom, with the frame format above.

### 2.3 Native SSH (Mac -> devbox)

#### Decision: system OpenSSH subprocess, not embedded `russh`

| | system `ssh` | `russh` (embedded) |
|---|---|---|
| `~/.ssh/config` incl. `Include`, `Match exec`, `ProxyJump`, `ProxyCommand`, `CanonicalizeHostname` | complete | partial; must re-implement |
| ssh-agent, 1Password/Secretive agents, FIDO/`sk-` keys, certificates, GSSAPI/Kerberos | all work | agent yes; sk/GSSAPI/cert edge cases weak |
| Duo / OTP / keyboard-interactive, SSO wrappers (NetBird, Teleport `tsh`, `cloudflared access`) | work, incl. reuse of user's ControlMaster (T3 #30605, #35345) | must implement each |
| known_hosts, `UpdateHostKeys`, `VerifyHostKeyDNS` | native | re-implement, easy to get wrong |
| Throughput / latency | excellent, mux via ControlMaster | excellent |
| Packaging | macOS ships OpenSSH | no external dependency |
| Control (sleep detection, channel errors) | via process exit + our app-level PING | in-process |

Corporate/devbox setups (bastions, `ProxyCommand` helpers, cert-based SSH) are the norm for "user works
mostly from a devbox"; matching them with a library is a long tail. T3 made the same call and still hit
issues only where it overrode the user's config (`ControlPath=none` #30605, `ConnectTimeout=10` #35345).
Keep `russh` as a possible future fallback only for platforms without OpenSSH (not needed: iOS/Android go
through the relay).

#### Connection procedure

1. **Resolve:** `ssh -G <alias>` -> hostname, user, port, `controlpath`, `controlmaster`
   (same as `command.ts:395-435`). Store the alias, not the resolved host, so config edits apply.
2. **Pick a master.**
   - If the user's config has a `ControlPath` and `ssh -O check <alias>` succeeds, use **their** master
     (2FA already done).
   - Otherwise start **our own** master:
     `ssh -o ControlMaster=yes -o ControlPath=~/Library/Application Support/tandem/cm/%C
      -o ControlPersist=600 -o ServerAliveInterval=10 -o ServerAliveCountMax=3
      -o RemoteCommand=none -o RequestTTY=no -N -f <alias>`.
     Do not force `ConnectTimeout` (respect the user's config; apply our own overall deadline of 60 s and
     show "still connecting..." with a cancel button rather than killing).
   - `BatchMode=no` with an askpass helper (below) so password/OTP prompts reach the UI.
3. **Bootstrap/ensure daemon:** `ssh -S <ctl> <alias> -- sh -s < bootstrap.sh` (script on stdin, run via
   login shell like `tunnel.ts:1246-1254` so PATH matches the user's). The script prints one JSON line:
   `{"os":"linux","arch":"x86_64","libc":"glibc","installed":["0.4.1"],"running":{"version":"0.4.1",
   "pid":1234},"can_download":true,"systemd_user":true,"linger":true}`.
4. **Install/update if needed** (see below), then **attach:**
   `ssh -S <ctl> -T <alias> -- ~/.tandem/bin/tandemd attach --stdio --client-version X`
   Its stdin/stdout is L0 for the protocol. `attach` connects to `$XDG_RUNTIME_DIR/tandem/d.sock`
   (fallback `~/.tandem/run/d.sock`, dir mode 0700), starting the daemon if not running, and then
   splices bytes. The daemon checks `SO_PEERCRED` uid == its own uid -> principal = owner.
5. Open as many attach channels as you like through the same master (one per window is fine; mux
   handles the rest).

This is the same shape as VS Code Remote-SSH and Zed's remote server (a proxy subcommand that survives
reconnects while the server keeps state) (verify against their current sources if you want details).

#### Daemon lifetime on the devbox

- **Single instance by `flock(~/.tandem/run/daemon.lock)`**, not PID files. A starting daemon that
  cannot take the lock exits and `attach` connects to the existing socket. This deletes most of T3's
  `REMOTE_LAUNCH_SCRIPT` (adoption, zombie checks, launcher ids, stale-lock recovery).
- Preferred: `systemd --user` unit `tandemd.service` installed by bootstrap when `systemctl --user` works;
  ask the user once to enable linger (`loginctl enable-linger`) so agents survive logout (T3's
  `linger-disabled` troubleshooting, `docs/user/background-service.md`). Fallback: `attach` spawns
  `setsid tandemd serve` detached (`nohup`-style) and records nothing but the lock.
- **Never stop the daemon on client disconnect.** Agents keep running when the laptop sleeps; that is the
  point. Idle shutdown only by explicit user action or `--idle-exit` when no sessions are active for N
  hours (off by default).
- OOM: set `oom_score_adj` so agent child processes die before the daemon (T3 `t3 service protect`).
- Run agents in their own process groups / cgroup slice (`systemd-run --user --scope`) when available, so
  a forkbomb or runaway build does not take the daemon down.

#### Environment and SSH agent pitfalls

- **PATH/env:** capture the login environment once per daemon start (`$SHELL -lic 'env -0'` with 10 s
  timeout, filter) and use it for spawning harness CLIs. Re-capture on demand ("Reload environment").
  T3 needs CLIs "on a non-interactive login shell's PATH" (doc) and ships a 90-line node discovery script
  (`tunnel.ts:383-470`) - a static Rust binary avoids that entirely.
- **`SSH_AUTH_SOCK` (T3 #11872):** the daemon must not hold a per-session forwarded agent socket path.
  `attach` updates a stable symlink `~/.tandem/run/ssh-agent.sock -> $SSH_AUTH_SOCK` (when forwarding is
  on) and the daemon exports `SSH_AUTH_SOCK=~/.tandem/run/ssh-agent.sock` to agents/terminals. When no
  client is attached, git-over-ssh falls back to whatever agent the devbox itself has; surface a clear
  error ("no SSH agent: connect from your Mac or configure a devbox key").
- Do not inherit `TMUX`, `SSH_CONNECTION`, `SSH_TTY` etc. into agents.

#### Install and update

- Ship **static musl binaries** for linux-x86_64 and linux-aarch64 (and darwin-arm64 for "Mac as host")
  - no glibc/musl split (T3 had to special-case a system `t3` for musl, `tunnel.ts:487-495`).
- Layout: `~/.tandem/versions/<semver>/tandemd`, `~/.tandem/bin/tandemd -> ../versions/<v>/tandemd`
  (atomic `ln -sfn` + rename), `.install-complete` marker written only after `tandemd --version` runs
  (T3 `tunnel.ts:572-588`). Version string validated as exact SemVer before use in paths (T3
  `tunnel.ts:1146-1158`).
- Source of bytes, in order: (1) already present; (2) remote downloads from our GCS bucket / GitHub
  release with `SHA256SUMS` **and** a minisign/ed25519 signature check by the bootstrap; (3) **upload
  from the Mac through the master** (`ssh -S ctl host 'cat > ~/.tandem/versions/.staging-XXXX/tandemd'`)
  for air-gapped devboxes - the Mac app bundles the Linux binaries (~10-15 MB each compressed).
- Update policy: client newer than daemon -> install the new version side by side, then restart the
  daemon. Agent harness processes are children of the daemon, so a zero-downtime handover (passing the
  listening socket and child PTY/pipe fds to the new process) is possible but complex; defer it.
  Practical v1: restart only when no turn is running (or the user confirms), then restart harness
  processes and resume them from persisted session state (Claude `--resume`, Codex thread id).
  Never downgrade a daemon (schema migrations; T3 `keeps_running_server`, `tunnel.ts:745-750`).
- Client older than daemon: daemon speaks `proto_min..proto_max`; capability flags gate features.

#### Askpass, host keys, orphans, rate limits

- **Askpass:** set `SSH_ASKPASS=<app>/tandem-askpass`, `SSH_ASKPASS_REQUIRE=force`, `DISPLAY` dummy if
  unset. The helper connects to a per-launch unix socket (path + random token in env
  `TANDEM_ASKPASS_SOCK`, `TANDEM_ASKPASS_TOKEN`) and the Tauri app shows the actual prompt text (password,
  "Duo passcode", etc.). Supports any number of prompts; nothing secret in env (contrast T3
  `auth.ts:80-92`). Offer "remember in Keychain" for passwords only.
- **Host keys:** never auto-accept. On `Host key verification failed`, show the fingerprint ssh printed and
  the exact command to run (T3 `command.ts:183-207`), or offer an in-app "trust this key" that runs
  `ssh -o StrictHostKeyChecking=accept-new` only for first-seen hosts after the user compares the
  fingerprint. Never on a *changed* key.
- **Orphans (T3 #28860):** our data channel is the ssh process's stdio, so when the app dies stdin EOF
  makes `attach` and `ssh` exit. Our own master is `ControlPersist=600` and exits on its own; on app quit
  send `ssh -O exit` for masters we created. Spawn ssh children in their own process group and kill the
  group on shutdown.
- **Don't hammer sshd (T3 #11287, #15616):** all channels go through one master; health checks are
  in-protocol PINGs, never new SSH sessions; reconnect attempts that need a *new TCP connection* are
  capped at 3/minute per host with jittered backoff 1 s -> 60 s.

#### Port forwarding (previews)

- Forward through the **protocol** (an L2 channel per TCP connection: client binds `127.0.0.1:<port>` on
  the Mac, daemon dials `127.0.0.1:<port>` then `[::1]:<port>` on the devbox, 5 s timeout), not with
  `ssh -L`. Same code path works over the relay for the phone and is permission-checked per principal.
  For heavy throughput (e.g. large asset dev servers) optionally use `ssh -S ctl -O forward -L` as a
  fast path when on SSH.
- Port discovery: daemon watches listening sockets owned by its uid (`/proc/net/tcp{,6}` + inode ->
  pid map to attribute ports to sessions/terminals); show them per session; auto-forward opt-in.
- Bind the **same port number** locally when free (OAuth callbacks, hard-coded `localhost:3000` in apps
  work), otherwise next free and rewrite displayed URL.
- Refuse forwarding to the daemon's own sockets/ports (T3 refuses its served port,
  `PreviewTunnel.ts:111-113`).
- Local listener hardening: bind 127.0.0.1 only; on macOS optionally check the connecting process's uid
  via `LOCAL_PEERPID`/`lsof` like T3 does (`05_remote.md` "local-owner check") - multi-user Macs are rare,
  make it a setting.
- In-app webview previews: Tauri's WKWebView on macOS cannot use a per-webview SOCKS proxy the way T3
  configures Chromium (verify current WKWebView proxy APIs - `WKWebsiteDataStore.proxyConfigurations`
  exists on macOS 14+). Simplest: point the webview at the forwarded local port.

#### Reconnect on sleep / network change

- Detection: (a) ssh process exit; (b) app-level PING timeout (30 s; 5 s probe after wake); (c) macOS
  `NSWorkspace.didWakeNotification` and `NWPathMonitor` path changes -> immediately send a PING with a
  3 s deadline; if it fails, kill the attach process and the master we own (TCP is almost certainly dead
  after a network change; waiting for `ServerAliveCountMax` costs 30-45 s).
- Reconnect: start new master (may prompt for 2FA again - if the user's own master was used, try it first)
  -> new `attach` -> `Hello{resume}` -> subscriptions resume from `seq`. UI shows cached state as
  "offline - reconnecting" and never pretends it is live (T3 `09_connection-runtime.md`).
- **Slow is not dead (T3 #39798):** if the transport answers PINGs but an RPC is slow, keep the
  connection and show per-request spinners; the daemon must answer PING from a dedicated task that never
  blocks on storage/agents.
- Backoff jittered 0.5 s -> 30 s, reset after 30 s connected (T3 resets after 30 s,
  `supervisor.ts:82`), unlimited while the window is open, paused while offline per `NWPathMonitor`.

### 2.4 Relay on Cloud Run (phones and guests)

#### Roles of the relay

1. Rendezvous + byte pipe between a daemon (outbound) and clients, by `daemon_id`.
2. Push notification sender (APNs/FCM credentials live here).
3. Optional static host for the web guest client (or put that on Firebase Hosting/GCS + CDN).

It never decrypts, never authenticates humans, has no database for v1 (in-memory routing table; push
tokens are given to it per request by the daemon).

#### Identities and keys

- **Daemon:** Ed25519 identity key `daemon.ed25519` (relay auth + signing route grants) and X25519
  static key `daemon.x25519` (Noise), stored `~/.tandem/keys/` mode 0600. `daemon_id =
  base32(sha256(ed25519_pub))[0..26]`.
- **Client device:** X25519 static key per device, in macOS Keychain / iOS Keychain (ThisDeviceOnly) /
  Android Keystore-wrapped file (Tauri plugin), and an `client_id = hash(x25519_pub)`.
- **Web guest:** ephemeral X25519 key per browser profile in IndexedDB (WebCrypto X25519 where available,
  else the WASM core).

#### Daemon <-> relay

```
daemon -> wss://relay.example/v1/daemon            (Sec-WebSocket-Protocol: tandem-relay.v1)
relay  -> {t:"challenge", nonce:<32B b64>, relay_time}
daemon -> {t:"auth", daemon_pub:<ed25519>, sig: Ed25519(nonce || "tandem-relay-v1" || relay_host),
           registration?: <registration token for private relays>, version}
relay  -> {t:"ready", daemon_id, max_conns, push:true}
```

- Private deployment: relay accepts only daemon keys in an allowlist or carrying a registration token
  you mint (prevents strangers using your relay as a free pipe).
- One daemon WebSocket multiplexes all its clients using relay frames:
  `u8 type (OPEN|DATA|CLOSE|PING|PONG|PUSH) | u32 conn_id | payload`. OPEN carries the client's route
  grant + IP country (for the daemon's audit log). DATA payloads are Noise ciphertext, opaque to relay.
- Daemon reconnects with jitter 1 s -> 30 s; on reconnect all client connections are torn down and
  clients resume at L3 (cheap: new Noise handshake ~1 RTT, then `Hello{resume}`).

#### Client <-> relay

```
client -> wss://relay.example/v1/connect?d=<daemon_id>   (subprotocol tandem-relay.v1)
client -> {t:"open", grant:<route grant>}               // first message
relay  : verify grant signature with daemon's ed25519 pub (known from the live daemon connection),
         check exp, rate limits; forward OPEN to daemon; then splice DATA both ways.
```

**Route grant** (daemon-signed, compact; issued at pairing/invite time and refreshed over the E2E
channel):

```
grant = base64url( cbor { v:1, d:daemon_id, k:client_key_hash | invite_id, role_hint:"device"|"guest",
                          exp:unix, n:nonce } ) "." base64url(Ed25519 sig)
```

The relay learns only "some client authorized by this daemon wants in". Even with a stolen grant, an
attacker cannot complete the Noise handshake without the client static key (or invite PSK). Grants let the
relay drop junk before it reaches the daemon and rate-limit per grant.

#### End-to-end encryption: Noise

- Library: `snow` (Rust), used in tandemd, in the Tauri client core (desktop + mobile, in Rust), and in
  the WASM build for browsers. One implementation.
- **Steady state:** `Noise_IK_25519_ChaChaPoly_BLAKE2s`. Client knows the daemon's static key (from
  pairing); daemon learns and authenticates the client's static key in message 1 and checks it against
  its device/member table. 1-RTT; client can send its `Hello` as the handshake payload (0.5-RTT data).
- **First contact (pairing/invite):** `Noise_IKpsk2_25519_ChaChaPoly_BLAKE2s` with `psk =
  HKDF(invite_secret)`. Possessing the QR/link proves authorization; the daemon then enrolls the client's
  static key with the role encoded in the invite. The invite secret is single-use (or N-use for team
  invites) and expires.
- **Prologue** = `"tandem-noise-v1" || daemon_id || relay_host` so a handshake cannot be replayed against
  another daemon/relay.
- Transport messages map 1:1 onto relay DATA frames (Noise max message 65535 B -> L2 frames <= 64 KiB fit
  after the 16 B tag; fragment larger L2 frames).
- Rekey: `rekey()` every 1 GiB or 1 h; a relay reconnect does a fresh handshake anyway.
- Revocation: removing a device key makes the next handshake fail and the daemon closes that client's
  live conns immediately (T3's live invalidation race, `ws.ts:4150-4160`).
- **What the relay sees:** daemon ids, client IPs, connection times, byte counts/timing. Optional:
  pad frames to 256 B buckets for chat-like traffic (cheap, not v1).
- **Direct paths for free:** because security is in Noise, the same encrypted stream can run over a
  direct WebSocket/TCP listener on the daemon (LAN or tailnet) - optional, off by default, never
  required. Clients try direct route first when configured, relay otherwise (T3 route priority).

#### Pairing a phone (QR)

1. Mac or CLI: `tandemd pair --role owner-device` (or "Add phone" in desktop UI, which asks the daemon over
   SSH). Daemon creates `invite {id, secret(32B), role, exp: now+10min, uses:1}`.
2. QR content: `tandem://pair#` + base64url(cbor {v, relay:"wss://relay.example", d:daemon_id,
   dk:daemon_x25519_pub, ik:daemon_ed25519_pub, i:invite_id, s:secret, g:route_grant, name:"devbox"}).
   ~200 bytes -> small QR. Secret only in the fragment / QR, never sent to the relay.
3. Phone generates its static key, connects, performs IKpsk2, sends `PairRequest {device_name,
   platform, push_token?}`.
4. Daemon shows a confirmation on the Mac ("Pair iPhone 'user-15'? code 4F7K") with a 4-char SAS derived
   from the handshake hash that the phone also displays - protects against a shoulder-surfed QR used by
   someone else in the 10 min window. Owner taps approve (T3's opt-in device approval made default for
   owner-level devices).
5. Daemon stores `{client_key, role, name, created, last_seen}`; returns long-lived route grant(s).

Non-owner (team member) pairing = invite link, section 2.6.

#### Cloud Run specifics (verify numbers against current GCP docs)

- WebSockets are supported, but each WebSocket is a request bounded by the **request timeout (max 60
  min)** -> both sides must reconnect at least hourly. Design resume as the normal path (it is).
- **Concurrency per instance max 1000** requests = 1000 sockets. Set `--concurrency=1000`,
  `--timeout=3600`, CPU always allocated (instance-based billing) so heartbeats/timers run,
  `--min-instances=1` to avoid cold starts on reconnect storms.
- **Session affinity is best-effort and instances are not addressable**, so a daemon socket on instance A
  and a client socket on instance B cannot be spliced without a backplane. Options:
  1. **v1: `--max-instances=1`.** A Rust/tokio relay pipes thousands of sockets on 1 vCPU; personal/team
     scale fits. Accept brief outages on instance replacement (both sides reconnect).
  2. Later: backplane via Memorystore Redis pub/sub for OPEN notifications + have the daemon open a
     *per-instance* data socket on demand (still needs instance targeting -> awkward on Cloud Run).
  3. Later: move relay to GKE/GCE behind a TCP/HTTP LB with consistent hashing on `daemon_id` (header or
     path), or run one relay per region with daemon-chosen region encoded in the grant.
  Recommendation: ship (1); revisit only if needed. Keep the relay stateless so moving is trivial.
- Put the relay behind a custom domain with Google-managed cert; HTTP/1.1 upgrade WebSockets.
- Abuse limits: max frame 80 KiB, per-daemon 64 concurrent client conns (configurable), per-IP connect
  rate, idle close after 75 s without PING, max 50 Mbit/s per daemon (token bucket).
- Observability: counts and latencies only; never log grants or payload bytes.

#### Push notifications for the phone

- Phone registers its APNs/FCM token with the **daemon** over E2E (not with the relay).
- Daemon -> relay `PUSH {platform, token, payload_ciphertext, collapse_id, priority}`. Payload encrypted
  to the device (key derived at pairing). iOS Notification Service Extension / Android FCM data message
  decrypts and renders "user-devbox: Claude needs approval to run `cargo test`". Fallback for v1: content
  free push ("Approval needed in session X") with the same API - still no secrets at the relay.
- T3 publishes redacted text (<= 160 chars) to its relay instead (`AgentAwarenessRelay.ts:207-211`); we
  avoid even that.
- Actionable notifications ("Approve"/"Deny") are sent back over the E2E channel when the app wakes;
  never as a relay HTTP call.

#### Mobile app behaviour

- iOS suspends sockets in background: on foreground probe (PING, 3 s) then resume from `seq` (T3
  "Foregrounding ... probe the established session", `09_connection-runtime.md`).
- Keep a local cache (SQLite) of recent sessions for instant display; mark stale.
- Approvals, prompt, interrupt, view diffs/terminal output, preview a forwarded port in an in-app webview
  via a protocol port channel (works through relay).

### 2.5 Principals, roles and permissions in tandemd

**Principals**

| Principal | Authenticated by | Default reach |
|---|---|---|
| `owner` (local) | SSH login -> `attach` -> `SO_PEERCRED` uid; or local unix socket | everything |
| `owner-device` | Noise static key enrolled with owner approval | everything except daemon-key and device-admin operations unless granted (configurable) |
| `member` | Noise static key enrolled via invite; has display name, optional email label | per-session role only |
| `guest` | invite PSK, ephemeral key, display name | single session, viewer or "suggest" |

**Per-session roles**

| Capability | owner | collaborator | viewer | guest (suggest) |
|---|---|---|---|---|
| Read transcript, plans, tool calls, outputs | yes | yes | yes | yes |
| See diffs / file browser (session worktree only) | yes | yes | yes (read) | configurable (T3 hides diffs from guests) |
| Presence, reactions, side comments | yes | yes | yes | yes |
| Send prompt | yes | yes (queued if busy) | no | queued as suggestion; owner/collaborator must accept (T3 guest model) |
| Interrupt / steer running turn | yes | yes | no | no |
| Approve: read-only tools, edits inside worktree | yes | yes | no | no |
| Approve: shell exec, network, writes outside worktree, MCP tools flagged dangerous | yes | only if owner granted `trusted` on this session | no | no |
| Change model / harness / **account** / permission mode | yes | no (request) | no | no |
| Open terminal (PTY) | yes | no (read-only view of owner's PTYs optional) | no | no |
| Forward preview ports | yes | per-port share by owner | per-port share by owner | per-port share by owner |
| Invite others / change roles | yes | no | no | no |
| Fork session (into own sandbox) | yes | yes, fork owned by owner, collaborator stays collaborator | no | no |

Rules:

- **Agent permission mode is capped by the initiator.** A turn started by a collaborator runs at
  `min(session.mode, collaborator_cap)` where the default collaborator cap is "ask for exec/network/
  outside-worktree" even if the owner's own turns run in auto/full mode. This is the "guests cannot run
  arbitrary commands without approval" guarantee: the gate is in the daemon's approval broker, not in UI.
  (T3 analogue: guest messages run "in the thread's current permission mode" only after the owner presses
  Send, `docs/user/guest-links.md`; peer links use narrowing mode ceilings, `05_remote.md`.)
- **Approval categories** are computed by the daemon from the harness's tool request (command, path,
  MCP server/tool annotation), not trusted from the client. Unknown -> most restrictive category.
- **Narrowing only** (T3): an invite can never grant more than the inviter holds; only owner invites.
- **Prompt-injection note:** content collaborators paste becomes agent input running with the owner's
  credentials. The per-initiator cap applies to the whole turn including follow-up tool calls.
- Every authorization decision is made per message on the daemon (T3 per-RPC model), with the principal
  bound to the connection by Noise/peer-cred, never by a client claim.

### 2.6 Multiplayer

#### Invites

- Link format: `https://tandem.example/j#` + base64url(cbor {v, relay, d, dk, ik, i:invite_id,
  s:secret, g:grant, sess:[session_id], role, exp, name:"user's devbox"}). Fragment only (T3
  `hostedPairing.ts` pattern). The web page is the static WASM guest client; it never sends the fragment
  anywhere except into the Noise PSK.
- Invite record on daemon: `{id, created_by, sessions[] | "workspace", role, max_uses, uses, exp,
  require_knock: bool, revoked}`. Default: role viewer, 1 use, 24 h, knock on.
- **Knock:** after the handshake the guest enters a display name; owner sees "Bob wants to join session
  X as collaborator" and approves -> key enrolled as `member` (persistent, can reconnect) or `guest`
  (expires with invite). Without knock, enrolled immediately.
- Revocation: revoke invite (no new joins), revoke member (kills live conns), "stop sharing session"
  (removes all non-owner access to that session). Archiving a session ends shares (T3 does the same).

#### Session state model (makes concurrency simple)

- Each session is a **single-writer actor** inside tandemd. All mutations (prompt, interrupt, approval
  response, mode change, queue edit) are commands to that actor; it validates role + state, appends
  events to the session log with `seq`, and broadcasts. Clients are pure projections. (T3's orchestrator
  also serializes commands: "checking state here is what makes a link redeem once and a message send
  once", `GuestShareDecider.ts`.)
- Event envelope:

```
Event {
  session_id, seq: u64, ts,
  actor: { principal_id, kind: owner|owner_device|member|guest|agent|system,
           display_name, device_label },
  op_id?: uuid,            // the client op that caused it (dedup + "your message" UI)
  body: PromptQueued | TurnStarted{prompt_ids} | AgentDelta | ToolRequested{request_id, category}
       | ApprovalResolved{request_id, decision, by} | Interrupted{by} | ModeChanged{by} | ...
}
```

- **Attribution to the model:** when multiple humans are present, prompts sent by non-owners are prefixed
  for the agent (`[Bob]: ...`), and the original text + actor is kept in structured metadata for UI (T3
  `GuestMessageAttribution` keeps "the attributed form the agent reads",
  `composerContext.ts:305-316`). Make it a session setting (some users want clean prompts).

#### Conflict rules

- **Prompts:** one turn runs at a time per session (harness constraint). New prompts while busy go to a
  **visible queue** (FIFO). Sender can edit/withdraw while queued; owner/collaborators can reorder or
  "send now" = interrupt + run. When the turn ends the daemon sends the next queued prompt (optionally
  batching consecutive prompts from different users into one turn with attribution - setting, off by
  default). This mirrors how Claude Code/Codex queue mid-turn input.
- **Approvals:** first valid response wins. Response carries `request_id` (and the tool request digest);
  the actor checks pending + role permission for that category; later responses get
  `AlreadyResolved{by, decision}`. UI shows "approved by Alice" to everyone. Owner can set "require owner
  approval" per session or per category.
- **Interrupt:** idempotent; first wins; logged with actor.
- **Mode/model/account changes:** owner only; applied at turn boundaries; announced as events.
- **Composer drafts:** per user, not shared (no CRDT needed for v1). Typing indicators via presence.
- **Session-level lock (optional):** owner can set "only I can prompt" (others suggest) for demos.

#### Presence

- Ephemeral channel (not persisted): `{principal_id, display_name, color, client_kind, viewing_session,
  viewing_item?, typing: bool, idle_since}`; heartbeats every 10 s, expire at 30 s. Broadcast diffs
  only. Shown as avatars on the session and next to the item being viewed.

#### Credentials stay with the owner

- Agents run as the owner's OS user with the owner's harness accounts (multi-account handling is another
  research doc). No principal other than owner/owner-device can list, switch, add or read accounts, MCP
  connector auth, env vars, secrets, or settings.
- Session snapshot sent to non-owners is a **projection**: strips account identifiers, env, absolute home
  paths (optional), MCP server configs, tool inputs marked secret; runs a best-effort redaction pass for
  known token formats (`sk-ant-`, `ghp_`, `AKIA`, JWT shapes) and for values of the owner's secret store
  over agent/tool output **before** it leaves the daemon. Document clearly that redaction is best effort
  (T3 simply warns "Anything the agent printed is visible").
- File access for non-owners is confined to the session's worktree (canonicalized, no symlink escape -
  T3 enforces writes inside workspace root, `04_environment-auth.md` "filesystem boundary").
- Cost control: per-member quotas (turns/hour, tokens/day) because they spend the owner's subscription;
  show who spent what.
- Audit log per session and per daemon: joins, role changes, approvals, port shares, interrupts.

### 2.7 Desktop UX for a devbox

- "Add machine" -> pick an SSH alias from `~/.ssh/config` (parse `Host` lines for suggestions; resolve via
  `ssh -G`), connect, bootstrap, done. No pairing code.
- Same machine reachable via SSH (Mac) and relay (phone): the daemon's `daemon_id` is the identity, so the
  desktop can also save a relay route for when SSH is unavailable (e.g. on a café network with port 22
  blocked) - the Mac pairs its own device key once over SSH automatically ("Enable relay access").
- Local Mac as host: `tandemd` runs as a LaunchAgent; the app talks to it over a unix socket.
- Desktop can be "remote only" (no local daemon), like T3.

### 2.8 Suggested crate/module layout

```
crates/tandem-proto      frames, mux, flow control, handshake types, resume
crates/tandem-noise      snow wrapper, pairing PSK, SAS, grants (also builds to wasm32)
crates/tandem-client     transport supervisor (ssh, unix, relay, direct), cache, used by Tauri + wasm
crates/tandem-ssh        ssh -G parsing, master mgmt, askpass server, bootstrap script, uploader
crates/tandemd           daemon: attach, serve, auth/principals, session actors, port forward, relay link
crates/tandem-relay      axum WS relay, push sender (APNs JWT, FCM HTTP v1)
apps/desktop, apps/mobile (Tauri 2), apps/guest-web (Solid + wasm client)
```

### 2.9 Phasing

1. SSH stdio transport + attach proxy + bootstrap/install + resume (single user). Port forwards.
2. Principal/role model in daemon (even with only the owner) so authorization is not retrofitted.
3. Relay v1 (single Cloud Run instance) + Noise + QR pairing + mobile app + content-free push.
4. Multiplayer: invites, knock, presence, queue, approval broker categories, projections/redaction.
5. Encrypted push payloads, direct LAN/tailnet route, relay scale-out if ever needed.

---

## 3. Pitfall checklist (from T3 code and issues)

- [ ] Do not override user SSH config knobs (`ControlPath=none` broke Duo #30605; `ConnectTimeout=10`
      broke SSO #35345). Add, don't replace; reuse the user's live master.
- [ ] Health checks never open new SSH sessions (#11287 ufw lockout); cap new connections per minute.
- [ ] A slow daemon is not a dead transport (#39798). Dedicated PING task; per-request timeouts in UI.
- [ ] Don't pin a per-session forwarded `SSH_AUTH_SOCK` into a long-lived daemon (#11872).
- [ ] Kill ssh children on app exit; prefer stdio channels that die on EOF (#28860).
- [ ] Version skew is permanent: handshake capability negotiation; never downgrade the daemon (#45518,
      `tunnel.ts:745-750`).
- [ ] Prove the binary runs before marking an install complete; atomic rename; lock installs
      (`tunnel.ts:540-588`).
- [ ] Split big messages and apply per-channel flow control; liveness must not depend on a large frame
      finishing (`socketFrameParts.ts`). Backpressure on every pipe (`PreviewTunnel.ts` drain).
- [ ] Heartbeat < 60 s through any proxy (`socketHeartbeat.ts`); Cloud Run caps any request at 60 min.
- [ ] Uploads as chunked binary channels, with progress and cancel (#45133).
- [ ] Secrets only in fragments/QRs; never in logs or socket URLs (T3 WS tickets); redact credential-shaped
      fields in error output (`command.ts:163-174`).
- [ ] Re-check share/invite validity on long-lived streams, not only at connect (T3 30 s recheck,
      `GuestShareService.ts:79`), and close streams on revocation immediately.
- [ ] Don't trust `Host`/route hints; verify daemon identity (Noise static key) before sending anything
      (T3 "Routes are untrusted hints", `05_remote.md`).
- [ ] Never fall back to the local machine when a preview tunnel fails (T3 SOCKS rule) - show an error.
- [ ] Refuse forwarding to the daemon's own endpoints (`PreviewTunnel.ts:111-113`).
- [ ] Missing data in a partial snapshot never implies deletion (`09_connection-runtime.md`).
- [ ] Reconnect never auto-replays mutations without op ids.
- [ ] Guests/collaborators: authorization in the daemon per message; UI hiding is discovery only (T3:
      "hiding from tool listings is only discovery", `04_environment-auth.md`).
- [ ] Anything agents print is visible to viewers; redact best-effort and say so.
