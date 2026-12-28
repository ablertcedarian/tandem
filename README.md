# tandem

> **Status: 0.1.0, early preview.** It works day to day for its authors, but expect rough
> edges and breaking changes between versions (data formats, settings, the protocol between the
> app and the daemon). The easiest way in is the prebuilt Mac app under
> [Releases](https://github.com/ablertcedarian/tandem/releases); you can also build it from source.

tandem runs coding agents (Claude Code, Codex, Gemini through Antigravity's `agy`) on a Linux
machine you own, and lets you drive them from a Mac app and from your phone. Threads, approvals,
diffs, worktrees, MCP servers and sign-ins live on that machine, so a turn you start on the laptop
keeps running when you close it, and you can pick it up on your phone.

```
Mac app ──ssh──▶ tandemd (your devbox) ──▶ claude / codex / agy
phone browser ──Tailscale──▶ tandemd (end-to-end encrypted, paired once)
```

- `crates/tandemd`: the daemon. Runs agents under a shim so they survive daemon restarts,
  keeps every thread in SQLite, fronts MCP servers, manages git worktrees.
- `apps/desktop`: the Tauri Mac app. Connects over ssh, installs and updates the daemon and the
  phone web app on the devbox for you.
- `apps/ui`: the SolidJS interface, shared by the Mac app and the phone web app.

## Set it up

**Easiest: let an agent do it.** Clone this repo on your Mac, open Claude Code (or another coding
agent) in it, and say:

> Read docs/SETUP-WITH-AN-AGENT.md and set tandem up for me.

It installs the toolchain, builds the app with your own signing key, gets your devbox ready and
walks you through the few steps only you can do (signing in, pairing your phone).

**Just the app:** download `tandem-macos-arm64.zip` from
[Releases](https://github.com/ablertcedarian/tandem/releases) (Apple Silicon, macOS 13 or later),
unzip it into Applications and skip step 1 below. It isn't notarized by Apple, so the first time
macOS refuses to open it: System Settings → Privacy & Security → **Open Anyway**. It doesn't
update itself; download the next release over it.

**By hand:**

1. **Mac** (Apple Silicon): `sh scripts/setup-dev.sh`, then
   `ditto target/release/bundle/macos/tandem.app /Applications/tandem.app`.
   Details: [docs/DEVELOPMENT.md](docs/DEVELOPMENT.md).
   **No Linux machine?** Skip step 2: in tandem, **Add machine** → **This Mac (local daemon)** runs
   the agents on the Mac itself (see [Mac only](#mac-only)).
2. **Devbox** (any Linux x86_64 or arm64 machine you can `ssh` into with a key):
   - Add it to `~/.ssh/config` under a short alias (e.g. `Host devbox`) and check
     `ssh devbox true` works without a password prompt.
   - Install the agent CLIs you want there: `claude`, `codex`, `agy`. They must be on the
     PATH of a login shell.
   - In tandem: **Add machine** → pick the alias. The app uploads and starts the daemon.
   - Settings → Accounts: sign each agent in. Settings → MCP servers: add servers (OAuth redirect
     `http://127.0.0.1:47823/oauth/callback` if a server asks you to register an app).
   - Optional, so the daemon comes back after a reboot: `sh scripts/install-daemon-service.sh devbox`.
3. **Phone**:
   - Install [Tailscale](https://tailscale.com) on the devbox and the phone (same tailnet,
     MagicDNS on).
   - In the Mac app: Settings → Network access → **Turn on over Tailscale**. It shows the
     address to open on the phone (`http://<devbox>.<tailnet>.ts.net:47822/`).
   - Open it in the phone's browser (add it to the home screen), then on the Mac go to
     Settings → Devices, show the pairing QR code, scan it with the phone and confirm the code.

New threads start in your home directory on the devbox; add a project (sidebar → **Add project**,
a path on the devbox) to give each thread its own git worktree of that repo. Rename or remove a
project from its menu (on the phone: **Projects**); removing it deletes its threads, never its files.
New threads ask
before running commands; change Settings → New thread defaults → Access to `full-access` if you'd rather
they never ask.

Each thread keeps a short summary at its bottom, written after a turn by the cheapest model of
that thread's own agent, so it uses a little of that account's quota. Turn it off in Settings
(**Summary at the bottom of each thread**).

### Mac only

tandem also works with just a Mac and a phone. The agent CLIs then have to be on the Mac, on the
PATH of a login shell (`zsh -lc 'command -v claude codex agy'` should find them; a PATH set only in
`~/.zshrc` doesn't count, put it in `~/.zprofile`). **Add machine** → **This Mac (local daemon)**
connects within a few seconds. The phone steps are the same, with Tailscale on the Mac instead of
a devbox. Agents only run while the Mac is awake. If something is off, look in
`~/.tandem/logs/daemon.log`.

## Updating

`git pull && sh scripts/setup-dev.sh --no-install-deps`, reinstall the app. On the next connect
it updates the daemon and the phone web app on the devbox. Running agents keep going.

If the Mac runs its own daemon ("This Mac"), also restart that one after reinstalling, when no agent
is working: `pkill -x tandemd`. The app starts the new version when it reconnects.

## Docs

[SPEC](docs/SPEC.md) (design), [DEVELOPMENT](docs/DEVELOPMENT.md) (building),
[REMOTE](docs/REMOTE.md) (phone, pairing, network), [MCP](docs/MCP.md),
[SANDBOX](docs/SANDBOX.md), [ACCOUNTS](docs/ACCOUNTS.md).

## License

MIT (see `LICENSE`). Third-party material and its licenses are listed in `THIRD_PARTY_NOTICES.md`.
