# Building tandem from source (macOS)

For a developer on their own Apple Silicon Mac, with a Linux machine reachable over ssh to run
agents on. No one else's keys are needed: the build generates your own daemon signing key.

## One command

```sh
git clone <repo> tandem && cd tandem
sh scripts/setup-dev.sh
```

It prints each step. First it checks the prerequisites and installs what is missing:
Xcode command line tools (it starts the installer and asks you to rerun), rustup and the
toolchain/targets in `rust-toolchain.toml` (+ `llvm-tools`), `cargo-zigbuild` and zig (Homebrew,
or `pip3 install --user ziglang` without Homebrew), `wasm-bindgen-cli` at the version
`Cargo.lock` pins, Node 24 (Homebrew `node@24`) with pnpm through corepack at the version in
`apps/ui/package.json`, then `pnpm install` in `apps/ui` and `apps/desktop`. Then it builds, in
order:

1. `apps/desktop/scripts/build-tandemd-musl.sh` (with `TANDEM_ZIGBUILD=1`): static
   `tandemd` for x86_64 and aarch64 Linux in `target/dist/`, signed with your dev key.
2. `apps/desktop/scripts/build-sidecars.sh --release`: askpass and the Mac's own `tandemd`,
   the signed daemons the app uploads, and (`build-web.sh`) the phone web app.
3. `pnpm tauri build --bundles app` with `TANDEM_ALLOW_DEV_KEY=1` and no updater artifacts:
   `target/release/bundle/macos/tandem.app`, not notarized.

Install with `ditto target/release/bundle/macos/tandem.app /Applications/tandem.app`. If macOS
refuses to open it, right-click it in Finder → Open.

Options: `--no-install-deps` (only check, list what is missing), `--skip-daemons`,
`--skip-sidecars`, `--skip-web`, `--skip-app`, `--dry-run` (check, then print the build
commands). The script is safe to rerun; after a `git pull`, rerun it to rebuild.

## Your daemon signing key

The app uploads `tandemd` to your Linux machines only if its minisign signature verifies
against the public key compiled into the app. On the first build,
`apps/desktop/scripts/dev-key.sh` creates `~/.config/tandem/tandemd-dev.key` (secret, 0600) and
`~/.config/tandem/tandemd-dev.pub`, and from then on every build on your Mac pins that `.pub`.
Keep the `.key` if you want rebuilt apps to keep accepting daemons you already signed; losing it
just means the next build makes a new pair (rebuild the daemons and the app together). Details
and the release-key rules: [DESKTOP-RELEASE.md](DESKTOP-RELEASE.md#which-daemon-key-a-build-trusts).

## The Linux machine

The app installs the daemon over ssh when you connect (`~/.tandem/bin/<version>/tandemd`) and
starts it on demand. Two optional scripts:

- `sh scripts/deploy-daemon.sh [--when-idle] [--no-build] HOST` builds the musl daemon for the
  host's architecture (`uname -m`) and swaps it in without interrupting running agents.
  `--when-idle` waits until no run is open (`tandemd open-runs`).
- `sh scripts/install-daemon-service.sh HOST` adds a `systemd --user` unit
  (`~/.config/systemd/user/tandemd.service`) and turns on lingering, so the daemon comes back
  after the machine reboots. Lingering may need `sudo loginctl enable-linger $USER` on the host;
  the script says so. Rerun it after a version bump. `--uninstall` removes the unit.
  Variables the daemon should see (API keys, proxies) go in `~/.tandem/daemon.env`.

## Day to day

- Rust: `export PATH="$HOME/.cargo/bin:$PATH"`; `cargo build -p tandemd`, `cargo test -p …`.
- UI dev loop: `sh apps/desktop/scripts/build-sidecars.sh` (debug sidecars and signed daemons),
  then `cd apps/desktop && pnpm tauri dev` (vite on :5173 plus a debug app). A debug build pins
  the same key as a release build and needs no `TANDEM_ALLOW_DEV_KEY`.
