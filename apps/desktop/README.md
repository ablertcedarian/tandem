# apps/desktop — Tauri 2 shell (macOS first)

The webview is `apps/ui`; this crate owns the transports through `crates/tandem-client`
(SPEC §9, §12):

- **ssh environments**: `ssh -G`, reuse of your ControlMaster (`ssh -O check`) or our own
  (`ControlPersist=600`, `ServerAliveInterval=10`, ControlPath under `~/.tandem/cm` only when you
  have none), askpass sidecar (`tandem-askpass`) on a per-launch 0700 socket with a
  constant-time token, host-key compare dialog, bootstrap probe over stdin, upload of the signed
  static `tandemd`, `tandemd attach --stdio`, port forwards on the master.
- **local daemon** (macOS): bundled `tandemd` registered as a LaunchAgent through
  `SMAppService` (`src/launchd.rs`, plist in `launchd/`).
- **IPC**: each connection's daemon payloads cross into the webview as one raw
  `ipc::Channel` message per frame (`pack_batch`), which `apps/ui` transfers straight into its
  decode Worker (`src/protocol/tauri.ts`, `batch.ts`). Sends are raw invoke bodies.
- **Commands** are the only IPC surface (`src/commands.rs`); `build.rs` declares them so
  `capabilities/main.json` grants each explicitly. No shell/fs/http plugins.

## Develop

```sh
sh apps/desktop/scripts/build-sidecars.sh          # askpass + tandemd sidecars, signed daemons
cd apps/desktop && pnpm install && pnpm tauri dev  # runs apps/ui's vite dev server
```

On Linux the shell builds for checking the Rust side (needs `libwebkit2gtk-4.1-dev
libsoup-3.0-dev librsvg2-dev libxdo-dev libssl-dev`):

```sh
cd apps/desktop/src-tauri && cargo clippy --all-targets -- -D warnings && cargo test
```

It is a separate cargo workspace (so the daemon workspace never needs WebKitGTK) that builds
into the repository's `target/`.

Static Linux daemons for upload: `sh apps/desktop/scripts/build-tandemd-musl.sh` (needs
`rustup target add x86_64-unknown-linux-musl` and `musl-tools`). Releases, signing,
notarization and the updater feed: `docs/DESKTOP-RELEASE.md`.
