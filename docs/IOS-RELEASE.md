# iPhone app: build, signing, push, TestFlight

How to take `apps/mobile` from this repository to an iPhone (SPEC §10.7, §12;
`docs/M5-INTERFACES.md` §10). Everything here runs **on the Mac** unless it says Linux. The
Linux devbox has already built and checked everything that does not need Xcode:

| Done on Linux | Command |
|---|---|
| Phone shell, offline queue, join/pair, push routing (TypeScript) | `cd apps/ui && pnpm typecheck && pnpm vitest run` |
| Phone layout end to end against a real `tandemd` (WebKit and Chromium at iPhone size) | `pnpm exec playwright test e2e/phone --project webkit` |
| Pair, stream, approve and route fallback over a real daemon's direct listener (phone viewport) | `pnpm exec playwright test e2e/direct --project webkit` |
| Rust side of the app and the push plugin (host target) | `cd apps/mobile/src-tauri && cargo clippy --all-targets -- -D warnings && cargo test` |
| Keychain store (`security-framework`, ThisDeviceOnly) for `aarch64-apple-ios` | scratch-crate `cargo clippy --target aarch64-apple-ios` of the `secure` module |
| Device-class performance (WebKit, CPU-throttled) | `cd apps/ui && pnpm bench:device` (bench/device/README.md) |

What Linux **cannot** do: compile the app for `aarch64-apple-ios` (Tauri's `objc2` helpers and
`zstd-sys` need clang with the iOS SDK), generate the Xcode project, compile the Swift plugin,
sign, run on a simulator or device, or talk to APNs. Those are the steps below.

You need: a Mac with Xcode 16 or newer, rustup, node 24, pnpm 9, Homebrew, and an Apple
Developer Program membership (team id `ABCDE12345` below is a placeholder for yours).

## 1. One-time: toolchains

```sh
xcode-select --install                       # if `xcrun --version` fails
sudo xcodebuild -license accept
rustup target add aarch64-apple-ios aarch64-apple-ios-sim
brew install xcodegen                        # tauri ios init uses it (it offers to install it too)
corepack enable && corepack prepare pnpm@9.15.4 --activate
cd apps/ui && pnpm install && cd ../mobile && pnpm install
```

Check the Rust side for the real target now that clang and the SDK exist:

```sh
cd apps/mobile/src-tauri
cargo check --target aarch64-apple-ios
cargo check --target aarch64-apple-ios-sim
```

## 2. One-time: Apple Developer portal

1. **Identifiers → App IDs → +**: bundle id `dev.tandem.mobile` (explicit). Capabilities:
   tick **Push Notifications**. Nothing else.
2. **Keys → +**: name "tandem relay APNs", tick **Apple Push Notifications service (APNs)**,
   environment **Sandbox & Production**, download `AuthKey_<KEYID>.p8` (only downloadable once).
   Note the **Key ID** and your **Team ID**.
3. Give the `.p8`, Key ID, Team ID and topic `dev.tandem.mobile` to the relay: it is the only
   holder of APNs credentials (M5-INTERFACES §3.5: token-based JWT, `.p8` in Secret Manager).
   Creating that secret is an infrastructure change for you to run or confirm (relay track,
   `infra/relay`); never commit the `.p8` and never paste it into a chat or a ticket.

## 3. One-time: generate the Xcode project

```sh
cd apps/mobile
export APPLE_DEVELOPMENT_TEAM=ABCDE12345     # or set bundle.iOS.developmentTeam in src-tauri/tauri.conf.json
pnpm tauri ios init
```

This creates `src-tauri/gen/apple/` (an XcodeGen `project.yml` and the generated
`tandem-mobile.xcodeproj`). Commit `gen/apple` except `build/` and `xcuserdata` (already in
`src-tauri/.gitignore`).

Then, once:

1. **Info.plist keys.** `src-tauri/Info.ios.plist` (camera text for the QR scanner,
   `NSLocalNetworkUsageDescription` for direct routes on the same Wi-Fi,
   `UIBackgroundModes = remote-notification`) is merged by the Tauri CLI into
   `gen/apple/tandem-mobile_iOS/Info.plist`. Confirm all three keys are there after the first
   build. There is deliberately no `NSAppTransportSecurity` exception and no
   `NSBonjourServices`: the app connects with native sockets (tokio TCP in the Rust library),
   which App Transport Security does not cover, and it never browses Bonjour;
   if your CLI version does not merge it, add them to `project.yml` under
   `targets.tandem-mobile_iOS.info.properties` and re-run `xcodegen` in `gen/apple`.
2. **Entitlements.** In `gen/apple/project.yml`, under `targets.tandem-mobile_iOS`, set
   ```yaml
   entitlements:
     path: ../../tandem-mobile.entitlements
   ```
   (or in Xcode: target **tandem-mobile_iOS → Signing & Capabilities → + Capability → Push
   Notifications**, then **+ Background Modes → Remote notifications**). The entitlement is
   `aps-environment = development`; App Store / TestFlight export switches it to `production`.
3. **Signing.** Xcode → target → Signing & Capabilities → Team = yours, "Automatically manage
   signing" on. Bundle identifier must read `dev.tandem.mobile`.
4. **Swift plugin package.** `plugins/tandem-push/ios` is linked by the Tauri build (the
   plugin's `build.rs` sets `ios_path("ios")`); no manual Xcode step. After a first
   `pnpm tauri ios build`, its unit tests run with
   `cd plugins/tandem-push/ios && swift test` (needs the generated `.tauri/tauri-api` package;
   if `swift test` cannot resolve it, run the tests from Xcode's Test navigator instead).

## 4. Before pairing: network access on the daemon

The phone reaches the daemon **directly** (docs/REMOTE.md): there is no relay yet. On the Mac
(or whichever machine runs `tandemd`), open Settings → **Network access**, tick **Tailscale**
and/or **This network (LAN)**, and turn it on. The page lists the routes a pairing QR will
carry, in the order the phone tries them (LAN addresses, then Tailscale addresses, then the
MagicDNS name), and whether each answers.

- **Tailscale on the iPhone** (recommended; works away from home): install the Tailscale app
  from the App Store, sign in to the same tailnet as the Mac, and leave its VPN on. MagicDNS
  names (`mac.tailnet-name.ts.net`) resolve through Tailscale's DNS while the VPN is on.
- **Same Wi-Fi only**: the LAN route needs nothing on the phone except the Local Network
  permission below. Guest or "client isolation" Wi-Fi networks block it.

## 5. Simulator

```sh
cd apps/mobile
pnpm tauri ios dev "iPhone 16"               # builds apps/ui, the Rust lib and the Swift plugin
```

A release build without a signing identity (to check performance; `ios dev` is a debug build):

```sh
(cd ../ui && ./node_modules/.bin/vite build)
export PATH=$HOME/.cargo/bin:$PATH LANG=en_US.UTF-8   # rustup's cargo; pod needs UTF-8
export CARGO_TARGET_DIR=$(git rev-parse --show-toplevel)/target   # where the xcode-script links from
CI=true pnpm tauri ios build --target aarch64-sim \
  --config '{"bundle":{"iOS":{"developmentTeam":"0000000000"}},"build":{"beforeBuildCommand":""}}'
xcrun simctl install booted src-tauri/gen/apple/build/arm64-sim/tandem.app
xcrun simctl launch booted dev.tandem.mobile
```

The placeholder team has to go through `--config` (the xcode-script does not see an env var);
the committed `gen/apple` project keeps `DEVELOPMENT_TEAM` empty. Deep links:
`xcrun simctl openurl booted "tandem://pair#…"` asks "Open in tandem?" and then opens Join.

Check, in order:

1. The app opens on the **phone shell** (thread list screen, "Join or pair" in the bar).
2. **Pair by QR**: on the Mac, open the desktop app → Devices → "Pair a phone"; the simulator
   has no camera, so paste the `tandem://pair#…` link into Join instead. The simulator shares
   the Mac's network, so the loopback or LAN route works; Join lists the routes it will try. The phone shows a
   6-character code; type it on the desktop. The environment appears and reconnects with the
   enrollment after an app restart (keychain item `dev.tandem.relay` / `enrollment:<id>`).
3. **Push on the simulator** (no APNs needed): with the app in the background,
   ```sh
   cat > /tmp/tap.apns <<'EOF'
   {"Simulator Target Bundle":"dev.tandem.mobile","aps":{"alert":"Approval needed","sound":"default"},"phase":"waiting_for_approval","opaque":"test"}
   EOF
   xcrun simctl push booted dev.tandem.mobile /tmp/tap.apns
   ```
   Tap the banner: the app opens the newest thread waiting for approval.
4. Safari → Develop → Simulator → tandem: the console must show no CSP violations from the app
   itself (agent HTML previews may log their own blocked loads; that is the isolation working).

## 6. Device

```sh
pnpm tauri ios dev --device                  # pick your iPhone (USB or same Wi-Fi, Developer Mode on)
```

Repeat section 5 with the camera: **Join or pair → Scan QR code** on the desktop's pairing QR.

- **Local Network prompt.** The first connection to a LAN address makes iOS ask "tandem would
  like to find and connect to devices on your local network". Allow it. If it was denied,
  LAN routes fail with "no route answered" while Tailscale routes still work: re-enable it in
  iOS Settings → Privacy & Security → Local Network → tandem. Tailscale addresses (100.x,
  MagicDNS) go through the VPN and do not need this permission.
- **Route switching.** With Tailscale on, pair on Wi-Fi, then turn Wi-Fi off: within a few
  seconds the environment reconnects over Tailscale (Settings → Environments shows "via …"),
  and a message typed during the switch is delivered once. Turn Wi-Fi back on: it moves back
  to the LAN route within about 30 seconds.

Then **real push** (needs the relay, which is deferred; skip until it ships):

1. Settings in the app → "Notifications (phone)" → turn on; allow the iOS prompt.
2. The app sends `push.register{platform: apns, token, environment: sandbox, app_id}` to every
   connected daemon (sandbox because the development profile says `aps-environment =
   development`).
3. Put the app in the background, start a turn from the desktop that needs an approval. A
   banner "Approval needed" arrives (text fixed by the relay; nothing from the thread). Tap it:
   the thread opens.

Then run the device benchmark (bench/device/README.md, "Real device").

## 7. TestFlight

```sh
cd apps/mobile
pnpm tauri ios build --export-method app-store-connect
# IPA: src-tauri/gen/apple/build/arm64/tandem.ipa
xcrun altool --upload-app -f src-tauri/gen/apple/build/arm64/tandem.ipa -t ios \
  --apiKey <ASC_KEY_ID> --apiIssuer <ASC_ISSUER_ID>        # or drag the IPA into Transporter.app
```

(`--apiKey` is an App Store Connect API key, not the APNs key; it lives in
`~/.appstoreconnect/private_keys/AuthKey_<ASC_KEY_ID>.p8`.)

In App Store Connect: create the app record for `dev.tandem.mobile` the first time, answer the
export-compliance question (the app uses standard encryption for its end-to-end sessions:
Noise with X25519, ChaChaPoly, BLAKE2s; check the current exemption wording yourself), add
internal testers, and install from TestFlight. TestFlight builds register with
`environment: production`, so the relay must hold the production-capable key from step 2.

## 8. Release checklist

- [ ] `cargo check --target aarch64-apple-ios` clean in `apps/mobile/src-tauri`.
- [ ] `pnpm typecheck && pnpm vitest run && pnpm exec playwright test e2e/phone e2e/xss` in `apps/ui`.
- [ ] Simulator: phone shell, paste-link pairing over a direct route, enrollment survives restart, simulated push tap.
- [ ] Device: QR pairing over LAN (Local Network prompt allowed) and over Tailscale; Wi-Fi off/on switches routes without losing or duplicating a queued message.
- [ ] Device: real APNs push in background, tap routes to the thread (once the relay ships).
- [ ] Device bench within the phone budgets (bench/device/README.md); numbers recorded in `docs/perf/`.
- [ ] Keychain: after deleting the app and reinstalling, the old enrollment is gone or ignored
      (ThisDeviceOnly items are not restored to another device; a reinstall on the same device
      may keep them, which is expected).
- [ ] No `.p8`, provisioning profile or certificate in git (`git status` clean of them).

### macOS desktop keychain check

The desktop shell stores the relay device key and enrollments (`dev.tandem.relay` /
`device-key`, `enrollment:<id>`) in the data-protection keychain (`use_protected_keychain`,
security-framework `OSX_10_15`), the only macOS keychain that honours
`AfterFirstUnlockThisDeviceOnly`. Checked here only with `cargo check --target
aarch64-apple-darwin`; on the Mac:

- [ ] Add a `keychain-access-groups` entitlement (`$(AppIdentifierPrefix)dev.tandem.desktop`)
      to the desktop app's entitlements and sign with the team; without it `SecItemAdd` to
      the data-protection keychain fails with `errSecMissingEntitlement` (-34018).
- [ ] Pair the desktop with a daemon, then run
      `security find-generic-password -s dev.tandem.relay -a device-key` (it must NOT be found:
      the item is not in the login file keychain) and confirm in Keychain Access, under
      "iCloud"/"Local Items", that the item exists with "This device only" and is not synced.
- [ ] Restart the app: the relay environment reconnects without re-pairing.
