# Setting tandem up (instructions for a coding agent)

You are a coding agent (Claude Code, Codex, ...) running on the user's Mac inside a clone of this
repository. The user wants tandem working on three things: **this Mac**, **their Linux devbox**
and **their phone**. Do the work yourself; stop and hand the user only the steps marked
**(user)**, which need their accounts, their eyes or their phone. Tell them plainly what to do,
wait for them to say it's done, then check it worked before moving on.

Ground rules:

- Explain each step in a sentence before you run it. Never type the user's passwords, tokens or
  one-time codes; they enter those themselves.
- Ask before installing anything system-wide that `scripts/setup-dev.sh` doesn't install, before
  using `sudo`, and before changing anything on the devbox other than what this file lists.
- If a step fails, read the error, fix the cause (missing tool, wrong PATH, ssh config) and
  rerun. Don't skip steps silently; if you can't fix something, say what and why.
- Keep a short checklist of the stages below and report progress against it.

## 0. Ask first

Ask the user, in one message:

1. Which Linux machine should run the agents? (an ssh alias or `user@host`; it needs to be
   reachable over ssh with a key, no password prompt). If they have none, the
   agents can run on the Mac itself: do section 2b instead of 2.
2. Which agents they use: Claude Code, Codex, Gemini (Antigravity `agy`). Any subset is fine.
3. Whether they want the phone set up now (needs Tailscale on the devbox and the phone).

## 1. The Mac

1. Check it's an Apple Silicon Mac (`uname -m` is `arm64`) running macOS 13 or later. Intel Macs
   aren't supported by the build yet: say so and stop.
2. Run `sh scripts/setup-dev.sh --dry-run` to see what's missing, then `sh scripts/setup-dev.sh`.
   It installs the toolchain (rustup, zig, wasm-bindgen, Node 24 + pnpm), generates the user's
   daemon signing key in `~/.config/tandem/`, and builds the daemons, the phone web app and
   `tandem.app`. The first build takes 10–20 minutes; run it in the background and keep the
   user posted. If it stops to install the Xcode command line tools, that's **(user)**: they
   click Install in the dialog, then you rerun the script.
3. Install: quit tandem if running (`osascript -e 'quit app "tandem"'`), then
   `ditto target/release/bundle/macos/tandem.app /Applications/tandem.app` and
   `xattr -dr com.apple.quarantine /Applications/tandem.app`, then `open -a tandem`.
   If macOS still blocks it: **(user)** right-click the app in Finder → Open.

Details: [DEVELOPMENT.md](DEVELOPMENT.md).

## 2. The devbox

Call the alias `HOST` below.

1. ssh: make sure `ssh -o BatchMode=yes HOST true` succeeds. If it doesn't:
   - No alias: add a `Host` block to `~/.ssh/config` (ask for the hostname/IP and user).
   - No key: create one with `ssh-keygen -t ed25519` if `~/.ssh/id_ed25519` is missing, then
     **(user)** runs `ssh-copy-id HOST` (it asks for their password once), or adds the public key
     through their cloud provider's console.
2. Check the box: `ssh HOST 'uname -m; cat /etc/os-release | head -2; command -v git'`. It must be
   Linux on x86_64 or aarch64 with git installed.
3. Agent CLIs, for the agents the user chose, installed so a **login shell** finds them
   (`ssh HOST 'bash -lc "command -v claude codex agy"'`):
   - Claude Code: `curl -fsSL https://claude.ai/install.sh | bash` (or `npm i -g @anthropic-ai/claude-code`)
   - Codex: `npm i -g @openai/codex` (needs Node on the box)
   - Gemini via Antigravity: install the `agy` CLI per Google's Antigravity instructions.
   Ask before installing Node or anything with `sudo` on the box. Check `ripgrep` (`rg`) is
   there too; agents work much better with it.
4. **(user)** In tandem: click **Add machine**, pick `HOST`, wait for it to connect. The app
   uploads and starts the daemon (`~/.tandem/bin/<version>/tandemd`) and the phone web app. Verify
   with `ssh HOST 'pgrep -af "tandemd --home"; ls ~/.tandem/web/index.html'`.
5. **(user)** In tandem: Settings → Accounts, sign each chosen agent in (each opens its own
   browser sign-in). Verify by asking them to start a new thread with each agent and send
   "say hi"; it should answer.
6. Optional but recommended: `sh scripts/install-daemon-service.sh HOST` so the daemon comes back
   after the devbox reboots. If it reports lingering is off, ask the user before running
   `ssh -t HOST sudo loginctl enable-linger $USER` (they type their sudo password).
7. Optional: MCP servers (Notion, Linear, Slack, ...) are added in Settings → MCP servers
   **(user)**. If a server needs its own OAuth app (Slack does), its redirect URL is
   `http://127.0.0.1:47823/oauth/callback`.

## 2b. Mac only (no devbox)

1. The agent CLIs must be on the Mac, where a **login shell** finds them:
   `zsh -lc 'command -v claude codex agy'`. Install the missing ones as in 2.3 (ask first). If one
   works in Terminal but this command doesn't find it, its PATH line is only in `~/.zshrc`: add
   the same line to `~/.zprofile`.
2. **(user)** In tandem: **Add machine** → **This Mac (local daemon)**. It connects within a few
   seconds. macOS may ask to allow tandem in System Settings → General → Login Items; that only
   matters for starting again after a reboot. Verify: `pgrep -x tandemd` and
   `ls ~/.tandem/run/daemon.sock ~/.tandem/web/index.html`.
3. If it doesn't connect, read `~/.tandem/logs/daemon.log` and
   `~/Library/Logs/tandem/desktop.log`. A daemon left over from an older version can hold the
   lock without answering: `pkill -x tandemd`, and the app starts a new one.
4. **(user)** Sign in and try each agent, as in 2.5. For the phone, follow section 3 with Tailscale
   on the Mac (its Mac app) in place of the devbox. Agents only run while the Mac is awake.

## 3. The phone

1. Tailscale on the devbox: check `ssh HOST 'tailscale status --self'`. If it's missing, ask, then
   install it (`curl -fsSL https://tailscale.com/install.sh | sh` needs sudo), and **(user)** runs
   `sudo tailscale up` on the box and signs in to their tailnet in the browser. MagicDNS should be
   on (it is by default).
2. **(user)** Install Tailscale on the phone and sign in to the same tailnet.
3. **(user)** In tandem: Settings → Network access → **Turn on over Tailscale**. The page then
   shows the phone address, like `http://<devbox>.<tailnet>.ts.net:47822/`. Read it back to the
   user and check from the Mac that it answers: `curl -sI http://<that address>/ | head -1`.
4. **(user)** On the phone, open that address in the browser and add it to the home screen. On
   the Mac, Settings → Devices → show the pairing QR code; scan it with the phone's camera, then
   confirm the code on the Mac. The phone then shows the same threads as the Mac.

## 4. Wrap up

Tell the user what's set up and what isn't, then the basics:

- New threads start in the home directory on the devbox. **Add project** (sidebar) with a repo
  path on the devbox gives each thread its own git worktree.
- New threads accept edits but ask before running commands. Settings → New thread defaults →
  Access → `full-access` makes them never ask.
- Updating later: `git pull`, then `sh scripts/setup-dev.sh --no-install-deps` and reinstall the
  app as in step 1.3. The app updates the devbox on its next connect without stopping running
  agents. With "This Mac", also run `pkill -x tandemd` after reinstalling, when no agent is
  working; the app starts the new version.
