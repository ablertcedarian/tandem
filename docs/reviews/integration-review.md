# Integration review (2026-12-04)

Two independent reviews of branch `integration` (M1–M4 + perf-store merged, glue at bf5db02).
Every finding below was verified against code by the reviewer. Line numbers refer to bf5db02.

## A. Correctness / security

1. **MAJOR: Codex `model.list` before the first session binds an account to the default login.** `daemon.rs:1365-1377` calls `harness.models(&info)`, then `codex/mod.rs:408-414` calls `server_for(&(self.config.accounts)(account))`. The default resolver (`codex/mod.rs:89-93`) returns `AccountHome::Default` with an empty env, and `serve.rs:103-105` never sets `codex.accounts` (Claude's accounts aren't set either). `server_for` caches by `account_id` only (`codex/mod.rs:205-210`). So the picker's `model.list{B}` starts an app-server keyed B that runs on `~/.codex`, and the later `open_session` reuses it. The thread silently runs on the default account's identity and quota.
2. **MAJOR: Codex rollback counts tandem runs, not Codex turns.** A failed `turn/start` still emits `TurnStarted` (`codex/session.rs:858-867`), and `actor.rs:1056-1059` / `303-307` count it. It goes wrong in both directions:
   - Revert drops too many turns: run1 ok (T1), run2's turn/start rejected (usage limit), run3 ok (T2), revert to checkpoint 1 → turns = 2, `beforeTurnId = T1`, so T1 is dropped too.
   - Revert drops too few: some Codex turns have no tandem ordinal: steer refused then re-queued (873), held steers re-queued (1319-1323), a steer racing completion (634).
   - When there are fewer than N turns or the revert fails, files are already restored and the user only gets a warning (902-911, 917-924). That violates SPEC §8 "reject before touching files".
   - `rollback()` ignores `self.unloaded`.
3. **MAJOR: stale `state.caps` after a harness switch.** `SelectHarness` doesn't refresh `state.caps` (`actor.rs:722-726`, `827-839`) and leaves `native_session_id` set while Closed. After Codex→Claude, `git.revert` passes `revert_plan` (`actor.rs:308`) and the files are reverted. Then:
   - If the session was idle-closed, it reopens on Claude with the Codex thread id as resume, and Claude ignores `Rollback` (`claude/session.rs:532`).
   - If it was open, no rollback is sent.
   - Either way the conversation is not reverted, with no notice.
4. **MAJOR (latent): ACP terminal commands inherit the whole daemon environment.** portable-pty's `CommandBuilder::new` starts from `vars_os()` (`pty/manager.rs:523-550`; only TMUX/STY/ZELLIJ are stripped). The allowlist (`acp/session.rs:1866-1870`, `acp/terminal.rs:23-28`) is only an overlay; the deleted `PipePty` did `env_clear`. Terminals also receive the `TANDEM_SECRET_ENV_*` reference paths (`acp/mod.rs:239-241, 251`), so a command can read the 0600 secret file. PTYs need env_clear plus an allowlist, and ACP terminals must not get secret paths.
5. **MINOR / spec deviation: fd-secret refs become plain env vars in long-lived harness processes** (`accounts/env.rs:193-222`). SPEC §6 says headless tokens are passed by fd. As built, the token is inherited by every tool command the agent runs.
6. **MINOR: orphaned shims run unsupervised for up to 30 min** (no startup sweep; `orphan.rs` is only called on relaunch). The CLI may keep editing the worktree after the "interrupted" checkpoint. Also, ChunkPolicy assumes the shim replay buffer covers crash loss, but crashes kill instead of reattaching.
7. **MINOR: `shims` entries are never removed** (`claude/mod.rs:370`, `acp/mod.rs:272`), so `ours` stays true forever.
8. **MINOR: port scan cost.** A full /proc sweep runs every 2 s while any harness session is open (`pty/ports.rs:285-288`). The `listeners.is_empty()` shortcut never fires because of the MCP gateway's own listener.

Checked and sound: conn.rs channel routing and credits; tandem-client raw channels and Tauri permissions; multiplayer authority (owner-only `authorize()` on every RPC); `mcp::deliver` file perms and tokens never in argv; no secret leakage into logs, argv or fixtures; shim socket dirs; store reads go through `thread_cols!()`; one shared PtyManager.

## B. Spec conformance / performance / tests

**Blockers (silent):**
1. Same as A1: a non-default Codex account runs on account 0's login.
2. **The native session id is never persisted.** `ThreadState.native_session_id` lives only in memory (`actor.rs:121`) and `Actor::load` doesn't restore it (`actor/task.rs:634-700`). After a 600 s idle unload or a restart, the next turn opens with `resume: None` (`task.rs:1593`):
   - Codex starts a new thread and the conversation is lost.
   - Claude reuses `--session-id` with the same thread-derived UUID (`spawn.rs:195-223`), which likely fails.
   - Codex rollback is also disabled after an unload (`actor.rs:1367`).
3. **Thread titles are not wired.** `harness::title::generate` has no caller (P0 "titles (M1)").
4. **Portable handoff on a harness or account switch is dead code.** `handoff::{prepare, compose, select, resume_failed}` have no callers. `switch_session` (`actor.rs:827-840`) starts the new agent blank. SPEC §6's automatic fallback on Codex `invalid_encrypted_content` is never called.

**Major:**
5. **Port forwards are unwired.** Tauri `forward_open`/`forward_close` (`apps/desktop/src-tauri/src/commands.rs:384-414`) have no UI caller. Port chips link to `http://localhost:<port>` (`features/terminal/index.tsx:122`), which is wrong over ssh. This also blocks the M2 SSH-forwarded OAuth loopback.
6. **`thread_read` MCP tool returns the newest 500 items with no paging** (`mcp/tools.rs:122-145` → `daemon.rs:1700-1708`). M1's paged `handoff/thread_read.rs` is unused.
7. **The updater is never triggered.** The plugin is registered, but nothing calls check/install. `DESKTOP-RELEASE.md:162` describes behaviour that doesn't exist.
8. **No native notifications.** `setNotifier` is never called (`features/notifications/index.tsx:30`) and there is no dock badge.
9. **No UI for `git.revert` or `git.worktree_create`.**
10. **Repo `tandem.json` (SPEC §11.3) is not implemented.**
11. **Inert settings:** `power.keep_awake` and `runs.auto_resume` are never read (`settings.rs:117-137`); there is no Mac power assertion.
12. **Other gaps:**
    - macOS port detection returns nothing (`pty/ports.rs:9-10`).
    - The drift job isn't scheduled.
    - Claude "always allow" (user scope) is downgraded to session scope (`claude/session.rs:1669-1684`).
    - `systemd_scope: false` (`serve.rs:91`).
    - The worktree/diff tandem MCP tools are missing (`mcp/tools.rs:62-99`).
    - "Copy MCP servers and tokens to environment X" (SPEC §0/§11.1) is missing.

**Minor:**
- ACP steer works in the driver but caps say false.
- `/` commands only appear after the first turn.
- Only the default Codex account is pre-warmed.
- The Codex version cached in a OnceCell is never refreshed.
- OAuth client order differs from SPEC.
- "Add machine" has no cancel.
- Diff comments are in-memory only.
- Doc drift:
  - `DESKTOP-RELEASE.md:182` gives the wrong Keychain account.
  - ACCOUNTS.md describes usage parsers the drivers don't use.
  - MCP.md says `deliver` has no caller.
  - The `codex_caps` comment is stale.
  - The ACP extra-accounts reason is stale.
  - ACP builds `session/new.mcpServers` itself, outside `deliver`.

**Performance:**
- **Port scan**, as A8: about 22 ms per scan over 563 pids, every 2 s per open session. It also reports the harness CLI's own sockets.
- **`THREADS_RECENT_ALL`/`_OF_PROJECT_ALL` and `SEARCH_TITLES` scan and temp-sort, with a correlated `max(seq)` per row.** At 5k threads × 200 events this takes 12.5 ms, against 0.11 ms indexed. The `hot_queries_search_an_index` plan test leaves them out.
- **Uncached actor load runs 2 git subprocesses** (`actor/task.rs:657-675`). Unmeasured.
- **`conn.rs` locks the `pty_views` mutex and scans the views on every loop iteration of every connection.** `tandem-client` clones the label per PTY message, and the shell copies each payload again.
- **Approval during a 50 MB upload: p95 54.4 ms, which MISSES the RTT + 50 ms budget.** The cause is blob commits on the shared SQLite writer; one earlier outlier reached 255 ms.
- **The SQLite synthetic 64 KiB stream writes 3.49 KB/KB, over the 3 KB budget.** SPEC §0 has not been restated.
- **Not measured:** frame→paint, token→pixels, keystroke→paint, thread switch (and no transcript cache exists), UI heap at 10k items, RSS (no bench exists).

**Tests:**
- No test runs `tandemd serve` with drivers. `tests/e2e.rs:36` and `apps/ui/e2e/daemon.ts:59` both pass `--no-drivers`, and `serve.rs:440-457` uses NoPty.
- The replay harness ignores `spec.account` and `spec.resume`, so blockers 1 and 2 are invisible to every test.
- `orphan.rs:97-101` passes vacuously when `target/debug/tandem-shim` is missing.
- The pty tests skip without python3.
- The Codex fixtures were hand-edited.
- The rollback path is tested only against a hand-written fake. No real Codex 0.173 recording of `thread/turns/list` + `thread/revert` exists, and the schema says revert needs a "paginated thread".
- The `--target drivers` bench is undocumented, and its Codex/ACP numbers include about 2 s of shutdown grace.
