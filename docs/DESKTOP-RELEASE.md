# Desktop release: signing, notarization, daemon signatures, updater

How to build a signed, notarized `tandem.app` on your Mac (SPEC §11.5). Everything here runs on
the Mac unless it says Linux. You need: Xcode (with command line tools), rustup, node 24,
pnpm 9, and your Apple Developer Program membership.

There are **three independent keys**:

| Key | Signs | Lives | Public half goes to |
|---|---|---|---|
| Developer ID Application certificate | the .app, its sidecars and the darwin `tandemd` (Apple code signing) | your login Keychain | Apple (notarization) |
| tandemd minisign key | every `tandemd` binary the app may upload over ssh | Keychain / password manager; never in git | compiled into the app (`TANDEM_MINISIGN_PUBKEY`) |
| Tauri updater key | the update archives the app downloads | Keychain / password manager; never in git | `tauri.conf.json` → `plugins.updater.pubkey` |

The repository ships **development** keys only: `crates/tandem-client/keys/tandemd-dev.pub`
(the original author's; secret half only on their machines at `~/.config/tandem/tandemd-dev.key`)
and a dev updater pubkey in `tauri.conf.json` (secret at `~/.config/tandem/updater-dev.key`).
Other developers get their own daemon dev key automatically (next section). Release builds must
replace both (steps 2 and 3). A dev-key build will reject release-signed daemons and vice versa:
that is the point of pinning.

### Which daemon key a build trusts

`crates/tandem-client/build.rs` picks the key compiled into `PINNED_PUBLIC_KEY`, first match:

| Source | When | Meant for |
|---|---|---|
| `env` | `TANDEM_MINISIGN_PUBKEY` is set at build time | release builds |
| `local` | `~/.config/tandem/tandemd-dev.pub` exists | your own dev builds |
| `repo` | otherwise: the committed `keys/tandemd-dev.pub` | the original author's dev setup (no `.pub` file there) |

The signing side matches it: `build-tandemd-musl.sh` and `build-sidecars.sh` sign with
`TANDEM_SIGNING_KEY`, else `~/.config/tandem/tandemd-dev.key`. When neither exists they generate
that key and its `.pub` (`apps/desktop/scripts/dev-key.sh`, `tandem-sign keygen`); an existing
key without a `.pub` that is not the committed key gets its `.pub` written. A `TANDEM_SIGNING_KEY`
that is missing is an error, never generated. Before signing, the scripts compare the key's
public half (`tandem-sign pubkey`) with what the build pins (`tandem-sign pinned`) and stop on a
mismatch; `build-sidecars.sh` also warns when a `target/dist` daemon it bundles was signed with
another key.

Trust rules:

- A **release-profile** desktop build that pins `local` or `repo` fails in
  `apps/desktop/src-tauri/build.rs` unless `TANDEM_ALLOW_DEV_KEY=1`, and then warns that the app
  is not for distribution. `scripts/setup-dev.sh` sets it for local builds. CI and release
  machines must set `TANDEM_MINISIGN_PUBKEY`, which overrides any `~/.config/tandem` file.
- A file in `~/.config/tandem` changes what a dev build trusts: anyone who can write it can make
  your next build accept daemons they signed. Treat `~/.config/tandem` like `~/.ssh`.
- `tandem-sign pinned` (built the same way) prints the key and source a build uses.

## 1. One-time: toolchains

```sh
xcode-select --install                      # if `xcrun --version` fails
rustup target add aarch64-apple-darwin x86_64-apple-darwin
corepack enable && corepack prepare pnpm@9.15.4 --activate   # or install pnpm 9 another way
cd apps/ui && pnpm install && cd ../desktop && pnpm install
```

## 2. One-time: the tandemd minisign release key

Pick one of the two tools; the signature format is the same (minisign, prehashed, with the
trusted comment `tandemd version=<v> target=<triple> sha256=<hex>`).

**a) `tandem-sign` (unencrypted key file, simplest):**

```sh
mkdir -p ~/.config/tandem && chmod 700 ~/.config/tandem
cargo run -p tandem-client --bin tandem-sign -- \
  keygen ~/.config/tandem/tandemd-release.key crates/tandem-client/keys/tandemd-release.pub
# Back the secret up in your password manager, e.g. as a secure note:
#   security add-generic-password -a "$USER" -s tandemd-release-minisign -w "$(cat ~/.config/tandem/tandemd-release.key)"
```

**b) the `minisign` CLI (password-protected key):** `brew install minisign`, then
`minisign -G -p crates/tandem-client/keys/tandemd-release.pub -s ~/.config/tandem/tandemd-release.minisign`.
Sign each binary yourself with
`minisign -S -s <key> -m <file> -t "tandemd version=<v> target=<triple> sha256=$(shasum -a 256 <file> | cut -d' ' -f1)"`
instead of `tandem-sign sign`.

Commit `crates/tandem-client/keys/tandemd-release.pub` (public). Release builds pin it with:

```sh
export TANDEM_MINISIGN_PUBKEY="$(tail -n 1 crates/tandem-client/keys/tandemd-release.pub)"
export TANDEM_SIGNING_KEY=~/.config/tandem/tandemd-release.key
```

(`TANDEM_MINISIGN_PUBKEY` is read at compile time by `tandem_client::sign::PINNED_PUBLIC_KEY`;
`TANDEM_SIGNING_KEY` is read by the build scripts.) Rotating the key means shipping an app with
the new pubkey before signing daemons with it.

## 3. One-time: the Tauri updater key

```sh
cd apps/desktop
pnpm tauri signer generate -w ~/.tauri/tandem-updater.key     # asks for a password
```

Put the printed public key into `apps/desktop/src-tauri/tauri.conf.json` →
`plugins.updater.pubkey` (replacing the dev key) and set the real feed URL in
`plugins.updater.endpoints` (a static `latest.json`, e.g. in the GCS bucket that will host
guest-web; until then the placeholder `updates.tandem.invalid` makes update checks fail
harmlessly). Builds read the secret from:

```sh
export TAURI_SIGNING_PRIVATE_KEY="$(cat ~/.tauri/tandem-updater.key)"
export TAURI_SIGNING_PRIVATE_KEY_PASSWORD='…'
```

## 4. One-time: Developer ID certificate and notarization credentials

1. Xcode → Settings → Accounts → (your Apple ID) → Manage Certificates → **+** →
   **Developer ID Application**. (Or create it at developer.apple.com → Certificates.)
2. Find the identity string:
   ```sh
   security find-identity -v -p codesigning
   # e.g. "Developer ID Application: Your Name (TEAMID1234)"
   export APPLE_SIGNING_IDENTITY="Developer ID Application: Your Name (TEAMID1234)"
   ```
3. Notarization credentials, either
   - **App Store Connect API key** (recommended): appstoreconnect.apple.com → Users and Access →
     Integrations → App Store Connect API → generate a key with the *Developer* role, download
     `AuthKey_<KEYID>.p8` once, then
     ```sh
     export APPLE_API_ISSUER=<issuer uuid> APPLE_API_KEY=<KEYID> APPLE_API_KEY_PATH=~/.private_keys/AuthKey_<KEYID>.p8
     ```
   - or **Apple ID + app-specific password** (appleid.apple.com → Sign-In and Security →
     App-Specific Passwords):
     ```sh
     export APPLE_ID=you@example.com APPLE_PASSWORD=<app-specific password> APPLE_TEAM_ID=TEAMID1234
     ```
   Tauri notarizes and staples automatically when these are set.

## 5. Every release

```sh
# (Linux devbox) static musl daemons the app uploads to Linux machines, signed:
TANDEM_SIGNING_KEY=~/.config/tandem/tandemd-release.key \
  sh apps/desktop/scripts/build-tandemd-musl.sh x86_64-unknown-linux-musl aarch64-unknown-linux-musl
#   aarch64 needs an aarch64 musl cross C compiler (MUSL_CC=aarch64-linux-musl-gcc), or use
#   cargo-zigbuild: `cargo install cargo-zigbuild; pip install ziglang; TANDEM_ZIGBUILD=1 sh …`
#   (zigbuild also works on the Mac, which avoids copying files around).
# Copy target/dist/tandemd-*-linux-musl{,.minisig} to the Mac's target/dist/.

# (Mac) bump the version in Cargo.toml (workspace) and apps/desktop/src-tauri/{Cargo.toml,tauri.conf.json}
export TANDEM_MINISIGN_PUBKEY=… TANDEM_SIGNING_KEY=… APPLE_SIGNING_IDENTITY=… \
       TAURI_SIGNING_PRIVATE_KEY=… TAURI_SIGNING_PRIVATE_KEY_PASSWORD=… APPLE_API_ISSUER=… APPLE_API_KEY=… APPLE_API_KEY_PATH=…
sh apps/desktop/scripts/build-sidecars.sh --release
#   builds tandem-askpass + darwin tandemd as sidecars, codesigns the darwin daemon copy in
#   resources/daemons with the hardened runtime *before* minisigning it (codesign rewrites the
#   file), and copies the musl daemons + signatures from target/dist. It also runs
#   build-web.sh: the phone web app (apps/ui + WASM transport) as resources/web/tandem-web.tar,
#   which the app installs into each ssh machine's <tandem home>/web when its version differs
#   (needs wasm-bindgen; without it the build only warns and the app installs no web app).
cd apps/desktop && pnpm tauri build --target aarch64-apple-darwin
```

Outputs under `target/aarch64-apple-darwin/release/bundle/`: `macos/tandem.app`,
`dmg/tandem_<v>_aarch64.dmg`, and for the updater `macos/tandem.app.tar.gz` +
`tandem.app.tar.gz.sig`.

Check before publishing:

```sh
app=target/aarch64-apple-darwin/release/bundle/macos/tandem.app
codesign --verify --deep --strict --verbose=2 "$app"
codesign -d --entitlements - "$app"                 # allow-jit only, hardened runtime flag set
spctl -a -vv "$app"                                 # "source=Notarized Developer ID"
xcrun stapler validate "$app"
ls "$app/Contents/MacOS"                            # tandem, tandem-askpass, tandemd
ls "$app/Contents/Library/LaunchAgents"             # dev.tandem.daemon.plist
ls "$app/Contents/Resources/daemons"                # tandemd-<target> + .minisig for each target
cargo run -p tandem-client --bin tandem-sign -- verify crates/tandem-client/keys/tandemd-release.pub \
  "$app/Contents/Resources/daemons/tandemd-x86_64-unknown-linux-musl"
```

## 6. Publish the update feed

Upload the `.tar.gz` and write `latest.json` next to it (the `endpoints` URL):

```json
{
  "version": "0.0.2",
  "notes": "…",
  "pub_date": "2026-12-10T12:00:00Z",
  "platforms": {
    "darwin-aarch64": {
      "signature": "<contents of tandem.app.tar.gz.sig>",
      "url": "https://<bucket>/desktop/0.0.2/tandem.app.tar.gz"
    }
  }
}
```

The app (`apps/ui/src/features/desktop`) checks the feed with `tauri-plugin-updater` at launch
and every 6 hours. A newer version is **offered, never installed silently**: a banner shows the
version and notes with **Install and restart** and **Later** ("Later" hides that version until a
newer one appears). Install downloads with progress, the plugin verifies the signature against
the pinned updater pubkey (a bad signature fails the install and the banner shows the error),
installs, and relaunches through `tauri-plugin-process`. A failed check (offline, feed down) is
silent and retried on the next tick. The shipped `endpoints` URL is a placeholder
(`updates.tandem.invalid`), so until it is replaced every check fails quietly. Daemon upgrades on each
environment follow SPEC §4.4: the next attach uploads the new signed `tandemd` side by side
under `~/.tandem/bin/<version>/`; a running older daemon keeps running until it is idle and
restarted.

## 7. First run on your Mac (things only the Mac can test)

1. Open the app from `/Applications` (SMAppService needs the installed, signed bundle).
2. Add a machine: pick an alias from `~/.ssh/config`. Expect the host-key dialog only for hosts
   not in `known_hosts`, your ssh agent / FIDO key to work as in Terminal, and a passphrase
   prompt only if your key is not in the agent. A live `ControlMaster` of yours is reused
   (`ssh -O check`); otherwise tandem starts one with `ControlPersist=600` under `~/.tandem/cm/`.
3. Local daemon: on the home screen's "Add machine" card press **This Mac**. The first time, macOS shows a Login Items
   notification; approve it in System Settings → General → Login Items. Check:
   ```sh
   launchctl print gui/$(id -u)/dev.tandem.daemon | head
   ls -l ~/.tandem/run/daemon.sock
   ```
4. Password hosts: tick "Remember in Keychain" once; the next connect must not ask
   (`security find-generic-password -s dev.tandem.desktop.ssh -a <user>@<hostname>:<port>`
   shows the item; the account is the resolved target from `ssh -G`, not the alias, so two
   aliases for the same machine share one entry).
5. Measure the IPC batch cost (SPEC §15): open a busy thread with Safari's Web Inspector
   attached (Develop menu → tandem; debug builds enable it) and record a Timeline: each frame
   should show one `Channel` message, one `postMessage` to the decode Worker and no long tasks.

6. Native notifications and dock badge: with the window in the background, let a turn finish
   (or ask for an approval). Expect the permission prompt once, then a macOS notification, and
   a red dock badge counting finished turns you have not opened; opening the thread clears its
   count. Clicking the notification brings the app forward but does not open the thread
   (`tauri-plugin-notification` reports no click on desktop).
7. Keep awake (`power.keep_awake`, on by default): on the local daemon start a long turn and run
   `pmset -g assertions | grep -i tandem`. Expect a `PreventUserIdleSystemSleep` assertion named
   "tandem: an agent turn is running" (the app's) and one from `caffeinate` (the daemon's) while
   the turn runs, and neither a few seconds after it ends or right after turning the setting
   off in Settings → Daemon. Then quit the app, start a long turn from the phone and expect the
   `caffeinate` assertion alone. (Linux daemons hold `systemd-inhibit --what=sleep:idle`.)
8. Port forwards over ssh: on a remote machine run `python3 -m http.server 8123` in a tandem
   terminal. The port chip appears; clicking it opens `http://localhost:<n>/` in your browser
   (`ssh -O forward` on the ControlMaster, local port 8123 when free); × closes the forward
   (`ssh -O check` still succeeds, `lsof -iTCP:<n>` shows nothing).
9. MCP OAuth over ssh: add a remote MCP server that needs OAuth on an ssh machine and press
   Sign in. The browser must complete the flow by itself (the redirect port is forwarded at
   the same number); if that port is taken on the Mac the panel says so and the paste fallback
   still works.
10. Updater: build 0.0.1 with your real pubkey and feed, publish 0.0.2 (§6), launch 0.0.1.
    Expect the banner, then install, relaunch and 0.0.2 in About. Tamper with the `.sig` in
    `latest.json` once and expect the install to fail with an error in the banner.

Report anything that fails here; none of it can be exercised on the Linux devbox. (The
macOS-only Rust, `src/launchd.rs`, `src/keychain.rs` and the IOPM assertion in `src/power.rs`, was type-checked there with
`cargo check --target aarch64-apple-darwin` in a scratch crate; the full app cannot be checked
for darwin on Linux because `objc2-exception-helper` needs the macOS SDK.)
