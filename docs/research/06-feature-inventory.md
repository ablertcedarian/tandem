# 06 - Feature inventory and UX worth copying (from T3 Code)

Status: research, 2026-12-03. Source: T3 Code at `/home/user/ref/t3code` (MIT, single squashed
commit `7b7ca65f`, so no usable git history; pitfalls below come from code comments and
`gh search issues --repo pingdotgg/t3code`). All paths are relative to `/home/user/ref/t3code`
unless absolute.

Who this is for: whoever builds tandem (Rust `tandemd` + SolidJS UI in Tauri desktop/mobile + web
guests). This doc lists what T3 ships, where it lives, how hard it is, and what tandem should
build first. Transport, provider adapters and auth have their own docs; here they come up only
where a product feature depends on them.

---

## 0. TL;DR

- T3 is a very big product: around 50 user-doc pages, 196 files in
  `apps/server/src/orchestration-v2/`, about 19k lines of MCP tool code in `apps/server/src/mcp/`,
  12 native modules in the phone app. **Do not try to match it.** About 15 of its features make
  the core loop work. Most of the rest is surface area that produced most of its bug reports.
- The core loop to copy for P0: **project, thread (optionally in its own worktree), composer
  (attachments, `/` commands, `$` skills, queue/steer), streamed transcript with a collapsible
  activity log, approvals/questions inline, per-turn checkpoint and diff, terminal drawer, model
  and account picker, permission modes, and phone push for "needs you / done / failed".**
- T3's biggest product mistakes, all of which tandem can design out from day one:
  1. **Killing and resuming the agent CLI often** (on Esc, model change, 30-minute idle, restart).
     Every resume misses Claude's prompt cache, which drains subscriptions 3-5x faster (#7338).
     Keep one long-lived harness process per thread.
  2. **MCP OAuth credentials kept per agent account** (`apps/server/src/mcpApps/McpSignIn.ts:20-21`
     "Agents keep the credential themselves"). With two Claude accounts the user signs in to every
     connector twice. Tandem should own MCP auth in the daemon and proxy MCP to each harness.
  3. **Persisting every stream delta as an fsynced event.** On a slow disk this stalled the server
     until clients dropped (#15707), and token-by-token streaming produced 1,102 events for one
     answer instead of 3 (#695). Coalesce deltas in memory and persist at item boundaries.
  4. **Multiplayer is limited to a 24-hour, single-guest, owner-approves-every-message link**
     (`packages/contracts/src/guestShare.ts`). Tandem's real multiplayer goal goes past this, so
     roles and presence must be in the core data model, not added on later.
  5. Push payloads carry the thread title, project title and headline **in plaintext** to the relay
     (`packages/contracts/src/relay.ts:119-131`). Tandem's relay is meant to be E2E, so push should
     carry no content, or content encrypted to the device.

---

## 1. Core object model (copy almost as is)

T3's thread record (`packages/contracts/src/orchestrationV2.ts:564-624`, `OrchestrationV2AppThread`)
is a good checklist of what a thread needs:

| Field group | T3 fields | Tandem note |
|---|---|---|
| Identity | `id`, `projectId`, `title` | Same. `projectId` may be null in a scratch thread (T3 uses `~/.t3/scratch/<date>-<slug>-<id>`, `docs/user/thread-sidebar.md`). |
| Agent binding | `providerInstanceId`, `modelSelection`, `runtimeMode`, `interactionMode` (`default` or `plan`), `activeProviderThreadId` | Tandem: `accountId` (a harness instance with its own credentials) + `harness` + `model` + `effort`. Keep the native session id per account so switching back resumes it natively. |
| Workspace | `branch`, `worktreePath` | Same. Also keep `baseBranch`. |
| Links | `pullRequests[]`, `issues[]`, `linkedPullRequest` | P1. |
| Lineage | `delegatedFrom`, `forkedFrom` (run, node or provider_thread), `lineage`, `workflowRun`, `handoff` | Keep `parentThreadId` + `forkedFrom{threadId, itemId}` in P0 (side chats and subagents need it). |
| Lifecycle | `archivedAt`, `settledAt`/`settledOverride`, `snoozedUntil`, `pinnedAt`, `pinOrderKey`, `activeOrderKey`, `autoSettleDisabledAt`, `lastVisitedAt` | Pin/archive in P0. Settle and snooze in P1 (they work well, see section 3.2). |
| Sharing | `guestShare` | Replace with `members[]` (role per user), see section 3.20. |
| Tools | `toolOverrides` (MCP servers and skills on or off per thread) | P1. |

Projects: a project is a folder on one machine: a git repo, a plain folder of several repos, or a
non-git folder (`docs/user/multi-repo-projects.md`). Device settings (theme, keybinding prefs) are
kept separate from server settings (providers, worktree rules), and server settings resolve in this
order: project override, then environment setting, then `t3.json`, then built-in default
(`docs/user/project-settings.md`, `docs/user/t3-json.md`). Copy that four-level order.

---

## 2. Feature inventory table

Complexity: S (days), M (1-2 weeks), L (several weeks), XL (a team-month or more). Priority uses
the task's definitions: **P0** is needed for a usable first version (drive Claude/Codex/ACP with
several accounts over SSH, transcript, approvals, MCP, worktrees + diff, terminal, mobile
approve/prompt, multiplayer invite).

| # | Feature | T3 location | Cx | Tandem |
|---|---|---|---|---|
| 1 | Projects / threads / scratch threads | `apps/server/src/orchestration-v2/ProjectStore.ts`, `ProjectionStore.ts`; `apps/web/src/components/Sidebar.tsx`; `docs/user/thread-sidebar.md` | M | **P0** |
| 2 | Worktree per thread (+ setup scripts, branch naming) | `apps/server/src/vcs/GitVcsDriver*.ts`, `vcs/worktreeRemoval.ts`, `worktreesDirectory.ts`, `apps/web/src/components/BranchToolbarEnvModeSelector.tsx` | M | **P0** (single repo); multi-repo P2 |
| 3 | Per-turn checkpoints + turn diff | `apps/server/src/orchestration-v2/CheckpointService.ts`, `CheckpointCaptureService.ts`, `vcs/checkpointCaptureIndex.ts`, `checkpointing/*` | L | **P0** (capture + diff); rollback P1 |
| 4 | Diff pane (turn / uncommitted / branch / commits), inline review comments to composer | `apps/web/src/components/DiffPanel.tsx`, `components/diffs/*`, `DiffWorkerPoolProvider.tsx`; `docs/user/diffs.md` | L | **P0** (turn + uncommitted + branch, comments); commits view P1 |
| 5 | Commit / push / PR "stacked actions" with AI messages | `packages/contracts/src/git.ts:20-147`, `apps/server/src/git/GitWorkflowService.ts`, `GitManager.ts`, `textGeneration/*`, `apps/web/src/components/GitActionsControl.tsx` | M | **P1** (commit+push early in P1; PR via `gh`) |
| 6 | Rewind / "Edit from here" / fork | `orchestration-v2/CheckpointRollbackService.ts`, `CheckpointRestoreSafety.ts`, `ContextHandoffService.ts`; `docs/user/composer.md#edit-an-earlier-prompt` | L | **P1** |
| 7 | Terminal drawer (server PTY, scrollback, replay) | `apps/server/src/terminal/Manager.ts`, `OutputProtocol.ts`, `NodePtyAdapter.ts`; `apps/web/src/terminal/ghostty/*` | L | **P0** |
| 8 | Built-in preview browser + agent `preview_*` tools | `apps/server/src/preview/*` (9.5k lines), `mcp/toolkits/preview*`; `docs/user/browser.md` | XL | **P2** (P1: "open port in system browser / SSH forward") |
| 9 | HTML visual replies (`html_render`) | `apps/server/src/htmlRender/HtmlRender.ts`, `apps/web/src/components/chat/HtmlRenderFrame.tsx` | M | **P1** |
| 10 | MCP Apps (ext-apps UI under tool calls) | `apps/server/src/mcpApps/*`, `apps/web/src/components/chat/McpAppFrame.tsx`; `packages/contracts/src/mcpApps.ts` | M | **P2** |
| 11 | User MCP servers injected into every harness | `docs/user/tools.md`; `orchestration-v2/Adapters/ClaudeAdapterV2.ts:2940-2990` (`claudeMcpQueryOverrides`); `mcpServerSecrets.ts` | M | **P0** |
| 12 | Daemon's own MCP server to agents (`t3-code`) | `apps/server/src/mcp/McpHttpServer.ts`, `McpSessionRegistry.ts`, `mcp/toolkits/*` | M (core) / XL (T3's ~90 tools) | **P0** with ~6 tools |
| 13 | Subagents: provider-native (read-only) + `delegate_task` (cross-harness) | `mcp/toolkits/orchestrator/tools.ts:92-132`, `orchestration-v2/DelegatedTaskQuestionReactor.ts`, `NativeChildWorkQuery.ts`; `apps/web/src/components/chat/ChildThreadApprovals.tsx`; `docs/user/subagents.md` | L | native display **P0**; `delegate_task` **P1** |
| 14 | Permission modes + approvals + questions | `packages/contracts/src/providerPolicy.ts:25-120`; `apps/web/src/components/chat/ComposerPendingApprovalActions.tsx`, `ComposerPendingUserInputPanel.tsx`; `docs/user/permission-modes.md` | M | **P0** |
| 15 | Composer: rich text, attachments, large-paste-to-file, chips (`@thread`, `@model`, `#PR`, file/diff/terminal context), queue vs steer, stash, recall | `apps/web/src/components/ComposerPromptEditorTiptap.tsx`, `components/chat/Composer*.tsx`, `composer-*.ts`, `composerDraftStore.ts`, `promptStashStore.ts`; `docs/user/composer.md` | L | **P0** subset (see section 3.15) |
| 16 | `/` commands and `$` skills | `apps/web/src/components/chat/useComposerMenuItems.ts`, `providerSkillSearch.ts`; `apps/server/src/provider/Drivers/ClaudeSkills.ts`, `ClaudeSkillDispatch.ts`, `provider/CodexProvider.ts:777` (`skills/list`) | M | **P0** |
| 17 | Model picker, effort, several accounts per harness, switch mid-thread with portable handoff | `apps/web/src/components/chat/ProviderModelPicker.tsx`, `ModelPickerContent.tsx`, `TraitsPicker.tsx`; `orchestration-v2/ProviderSwitchService.ts`, `ContextHandoffService.ts`; `docs/user/portable-handoffs.md` | L | **P0** (picker + accounts + same-harness switch); cross-harness handoff **P1** |
| 18 | Usage and limits view across accounts | `apps/server/src/usage/*`, `provider/claudeUsageLimits.ts`, `codexUsageLimits.ts`, `ProviderUsageLimitsIngestion.ts`; `apps/web/src/components/usage/*`, `chat/ComposerUsageLimits.tsx`; `docs/user/usage.md` | M (limits) / L (cost history) | limits **P1** (P0: show the limit hit + reset time); token/cost history P2 |
| 19 | Notifications: desktop OS notifications + sound + badge; mobile push, Live Activities, widgets | `apps/web/src/components/ThreadNotificationCoordinator*.ts`, `threadNotifications.ts`; `apps/server/src/relay/AgentAwarenessRelay.ts`; `packages/contracts/src/relay.ts`; `apps/mobile/src/features/agent-awareness/*`, `src/widgets/*` | M | push + desktop notify **P0**; Live Activity/widgets P2 |
| 20 | Guest links (watch + propose messages) | `apps/server/src/guest/*`, `orchestration-v2/GuestShareDecider.ts`, `packages/contracts/src/guestShare.ts`; `docs/user/guest-links.md` | M | **P0**, extended into real multiplayer |
| 21 | Keybindings with `when` clauses, command palette | `apps/server/src/keybindings.ts`, `apps/web/src/keybindings.ts`, `components/CommandPalette*.tsx`; `docs/user/keybindings.md` | M | palette + fixed shortcuts **P0**; user-editable `keybindings.json` P1 |
| 22 | `t3.json` project config (scripts, worktree defaults) | `packages/contracts/src/t3ProjectFile.ts`, `apps/server/src/vcs/VcsProjectConfig.ts`; `docs/user/t3-json.md` | S | **P1** (`.tandem.json`/`tandem.toml`) |
| 23 | Project actions (setup/dev/test buttons, run on worktree create/settle) | `apps/web/src/components/ProjectScriptsControl.tsx`, `projectScripts.ts` | S | **P1** |
| 24 | Settle / snooze / pin / Working section / auto-settle | `apps/web/src/components/Sidebar*.ts`; `docs/user/thread-sidebar.md` | M | pin/archive **P0**; settle/snooze **P1** |
| 25 | Side chats (`/side`, `/btw`) | `useComposerMenuItems.ts:282-289`; `ContextHandoffService.ts:310` | M | **P1** |
| 26 | `/goal` across turns | `docs/user/composer.md#goals` (pass-through to harness) | S | **P1** (pass-through only) |
| 27 | PR review page, review guides, PR watching ("babysit") | `apps/server/src/pullRequest/*` (6.5k lines), `PullRequestWatchService.ts`; `docs/user/source-control.md` | XL | **P2** (PR watching P1) |
| 28 | Issue trackers (GitHub, GitLab, Linear, Jira) | `apps/server/src/issue/*`, `packages/issue-tracker-*` | L | **P2** (agents can use the trackers' own MCP servers) |
| 29 | 9 source-control hosts | `packages/source-control-*` | XL | **P2**, GitHub via `gh` only in P1 |
| 30 | Scheduled tasks + webhooks | `apps/server/src/scheduledTasks/*`; `docs/user/project-settings.md#scheduled-tasks-and-webhooks` | M | **P2** |
| 31 | Workflows (durable TS scripts) | `apps/server/src/workflows/*` (9k lines); `docs/user/workflows.md` | XL | **P2 / skip** |
| 32 | Triage (agent investigates the app itself) | `apps/server/src/triage/*`; `docs/user/triage.md` | S | **P1** (cheap and useful) |
| 33 | Secrets: 1Password refs, `request_secret` private card | `apps/server/src/secrets/*`, `apps/web/src/components/chat/SecretRequestCard.tsx`; `docs/user/secrets.md` | M | `request_secret` **P1**; 1Password P2 |
| 34 | Prompt links / thread links | `apps/web/src/components/promptLinks/*`, `remoteOpen.ts`; `docs/user/prompt-links.md` | S | **P1** |
| 35 | Outside agents over MCP (`/mcp` with OAuth), `t3 thread` CLI | `docs/user/outside-agents.md`; `apps/server/src/mcp/McpHttpServer.ts`; `apps/server/src/cli/*` | M | CLI **P1**; external MCP P2 |
| 36 | Import existing Claude/Codex sessions | `apps/server/src/claudeHistoryWorker.ts`; `docs/user/welcome-page.md` | M | **P1** |
| 37 | Voice input | `apps/server/src/speech/*`, `apps/mobile/modules/t3-voice-transcription` | M | **P2** (the phone OS keyboard dictation is enough) |
| 38 | Devices (iOS sim / Android emulator streaming) | `apps/server/src/device/*`; `docs/user/devices.md` | XL | skip |
| 39 | Linked environments, thread move between machines | `apps/server/src/peer/*`, `peer/handoff/ThreadHandoff.ts` | XL | **P2** |
| 40 | Managed policy (enterprise) | `apps/server/src/policy/*` | M | skip |
| 41 | Appearance/themes/VS Code theme import | `apps/web/src/themeCss.ts`, `vscodeThemeImport.ts` | M | light/dark **P0**, rest P2 |
| 42 | Activity log modes (show all / hide successful / hide all / Zen) | `docs/user/activity-log.md`; `apps/web/src/components/chat/WorkLog.tsx`, `TimelineWorkGroupRows.tsx` | S | **P0** (default + "hide successful") |
| 43 | Find in thread, find in diff | `docs/user/keybindings.md#find` | S | **P1** |
| 44 | Storage cleanup for worktrees | `apps/server/src/storageCleanup.ts`; `docs/user/project-settings.md#storage-cleanup` | M | **P1** |
| 45 | Text generation for titles/commits via a cheap model | `apps/server/src/textGeneration/*` | S | **P0** for titles (use the thread's own harness or a small API model) |

---

## 3. Feature notes (what it does, how T3 built it, what to copy)

### 3.1 Projects, threads, scratch

- **What it does**: the sidebar lists threads grouped as Pinned / Active / (Working) / Settled /
  Snoozed. "New thread" opens a project picker. `mod+alt+n` starts a no-project scratch thread
  that can later be promoted with "Turn into project" (`docs/user/thread-sidebar.md`).
- **Background start**: `mod+Enter` in a new thread submits it and opens a fresh draft with the
  same settings. **Same prompt, several models**: shift-click several models and each one gets its
  own thread and worktree (`apps/web/src/components/chat/useMultipleModelSend.ts`). This is cheap
  to build once worktrees exist, and very good for comparing Claude and Codex. **P1.**
- **Copy reference**: `mod+shift+c` copies the PR URL if there is one, otherwise a thread link
  that pastes as a chip in any composer.
- **Pitfall** (#27443, 69 comments): the client asked for a thread's history before the server
  had created the thread, read the `not_found` reply as "deleted", and never subscribed again. The
  thread stayed empty for the whole run. Tandem: let the client create the thread id (ULID/UUIDv7)
  and send it with the first message, so subscribe-before-create is legal, and "not found" while
  a create is pending means "keep waiting", not "deleted".

### 3.2 Settle / snooze / Working section (P1, very good UX)

- Settle = done for now. The thread is still searchable, any new message reactivates it, and idle
  terminals close. Snooze = hidden until a set time, but it **wakes early on approvals, questions,
  errors or new messages**. Archive = refuses new messages (`docs/user/thread-sidebar.md` table).
- Auto-settle after 7 days idle or when the linked PR merges. Pending approvals or running work
  block it.
- Undo toast for 5 s on every sidebar action (`thread.undo`, `mod+z`).
- "Working" section: running threads collapse below Active and come back to the top when they
  finish or need input. This is the right way to sort many parallel agents.
- **Pitfall**: offline settle/snooze needs a conflict rule. T3 lets the remote state win if the
  thread changed in the meantime. With multiplayer, tandem should put these mutations through the
  daemon's single writer.

### 3.3 Worktrees per thread (P0)

- Workspace mode per thread: **Local** (the project checkout) or **New worktree** (own branch +
  dir). Default from `defaultThreadEnvMode` in `t3.json`. `mod+shift+x` picks the mode;
  `mod+shift+l` reuses the previous worktree (`docs/user/keybindings.md`).
- Branch naming: static prefix (default `t3/`), a model-chosen semantic prefix, or custom
  instructions; falls back to a temporary name on collision (`docs/user/project-settings.md`).
  #272 asked for names based on the repository instead of a hard-coded prefix.
- Setup scripts: `runOnWorktreeCreate` with `async: true` (agent starts at once) or `false`
  (wait). Skipped for agent-created worktrees below Full access (`docs/user/t3-json.md`).
  Copy this guard.
- Shared checkouts: `apps/server/src/git/sharedCheckoutGuard.ts:41` "Switching a shared
  checkout's ref moves every thread working in it, mid-turn included". T3 blocks branch
  switches while another thread runs in the same checkout. **Copy this.**
- Worktree location is settable per machine; cleanup rules: inactive N days, N days after
  settle, merged PR, or no commits beyond default. Safety: never remove active or shared
  worktrees; "keep if uncommitted changes" is the default (`docs/user/project-settings.md#storage-cleanup`).
  Users do run out of disk (FAQ: "Worktrees are eating my disk").
- Fast checkout on macOS via APFS clonefile from a cache (Labs). On a Linux devbox tandem can use
  `git worktree add` plus reflink (`cp --reflink=auto`) for build dirs. P2.
- Missing worktree recovery: if the folder is gone, T3 pauses sending and offers "Check again",
  "Choose folder" or "Continue without project" (`apps/server/src/workspace/restoreMissingWorktree.ts`).

### 3.4 Checkpoints, turn diffs and rollback (P0 capture + diff, P1 rollback)

How T3 does it (worth copying closely, it is well thought out):

- Every turn captures a snapshot of the whole working tree as a git commit under a private ref
  namespace: `refs/t3/orchestration-v2/checkpoints/<base64url(sha256(scopeId)[:32])>/ordinal/<n>`
  (`apps/server/src/orchestration-v2/CheckpointService.ts:37,287-299`).
- The capture uses a **scratch index file** (`GIT_INDEX_FILE` under the common git dir,
  `t3-checkpoint-index-<uuid>`). It runs `git add -A`, then `write-tree`/`commit-tree`/`update-ref`.
  The user's real index and HEAD are never touched (`apps/server/src/vcs/GitVcsDriver.ts:1309-1420`).
- Speed trick: keep the scratch index of the last capture per scope so the next `git add` trusts
  stat data and does not rehash every file (`apps/server/src/vcs/checkpointCaptureIndex.ts:13-15`).
  Indexes of scopes idle for 14 days age out.
- Robustness flags on capture: `core.fsmonitor=false`, `core.splitIndex=false`,
  `core.ignorestat=false`, `sparse.expectFilesOutsideOfPatterns=false`; a private temporary
  objects dir so cleanup cannot delete another git writer's objects; LFS objects stored in a
  private dir and then published (`GitVcsDriver.ts:1311-1400`).
- **Turn diff = diff(checkpoint n-1, checkpoint n) filtered to "authored paths"**, so files that
  came in through `git pull`/`merge`/`rebase` during the turn are left out
  (`apps/server/src/checkpointing/CheckpointStore.ts:58-64`, `docs/user/diffs.md`). Late snapshots
  must not postdate the turn's own commits (`seenAt`, `CheckpointStore.ts:21-31`).
- Rollback: "Edit from here" gives "Revert and keep changes" (conversation only) or "Revert files
  too". Files can only be reverted in worktree threads when no other thread or session shares
  the directory (`orchestration-v2/CheckpointRestoreSafety.ts`, `docs/user/composer.md`). The
  harness's own history is rewound only where the harness supports it (`provider/CodexThreadRevert.ts`).
- **Pitfall #26227 (open, 35 comments)**: in a workspace with 170k new files the capture's
  `git add -A` hit the default 30 s git timeout every time and never succeeded. Each killed attempt
  left a `tmp_objdir-bulk-fsync-*` directory behind. Tandem: (a) have no blanket timeout on
  capture, or one that adapts to repo size; (b) cap captured file size and count, and report
  "checkpoint skipped: workspace too large" instead of retrying forever; (c) clean temp object
  dirs at startup; (d) one capture lane per thread with a global cap on git processes, as T3 has
  (`CheckpointCaptureService.ts:27`).
- Rust: use the `git` CLI for capture (it has fsmonitor, LFS and the attribute rules right). Use
  `gix` only for fast reads (status, ref listing). Do not write a custom snapshotter.

### 3.5 Diff review (P0)

- Diff pane sources: **Turn changes**, **Uncommitted**, **Changes** (branch vs base), **Commits**
  (newest 100) (`docs/user/diffs.md`). Split/unified, colorblind palette, hide whitespace,
  collapsed by default, find-in-diff with `mod+f` that unfolds matching files.
- **Inline review comments**: select lines in a diff or file and the comment becomes an inline
  **context chip in the composer**, so feedback from many files goes to the agent as one message.
  This is T3's best review UX; copy it exactly. Mobile has the same flow
  (`apps/mobile/src/features/review/ReviewCommentComposerSheet.tsx`).
- Rendering: `@pierre/diffs` with a worker pool (`apps/web/src/components/DiffWorkerPoolProvider.tsx`).
  Mobile uses a native diff view module (`apps/mobile/modules/t3-review-diff`). For Solid: render
  diffs in a web worker (tokenize with Shiki or tree-sitter wasm), virtualize by file, and send
  only visible hunks to the main thread. Rust can produce the hunks directly (gix/imara-diff) so
  the client never has to parse large patches.
- Workspace file viewer/editor beside the chat, read-only outside the workspace; edits over
  remote need the `filesystem:write` scope.

### 3.6 Commit / push / PR (P1)

- One "Git actions" control with stacked actions: `commit`, `push`, `create_pr`, `commit_push`,
  `commit_push_pr` (`packages/contracts/src/git.ts:20-26`). Progress streams as `action_started`,
  `phase_started` (branch/commit/push/pr), `hook_started/output/finished`, then
  `action_finished/failed` (`git.ts:28-41`). The input names `expectedBranch` and fails if the
  checkout moved (`git.ts:141-142`). Copy that guard.
- Commit and PR text come from a cheap model following "repository conventions" or custom
  instructions (`apps/server/src/textGeneration/*`).
- **Push hooks below Full access**: if the push would run `pre-push`/`reference-transaction`
  hooks, T3 asks every time and names the hook files and commands; there is no "always allow"
  (`docs/user/permission-modes.md`, `ProviderApprovalPushHooks` in `providerPolicy.ts:79-87`).
  Copy this; hooks are arbitrary code.
- "Remove agent credits when merging" strips `Co-Authored-By`/generated-by trailers. A cheap
  option users like.
- PRs are linked to threads automatically by branch, and `gh pr create` in a thread links too.

### 3.7 Terminal (P0)

- PTY runs on the host. Server-side scrollback is **5,000 lines / 8 MiB** per terminal, kept
  across reconnects (`docs/user/terminal.md`).
- Wire protocol lessons from `apps/server/src/terminal/OutputProtocol.ts`:
  - flow control is a **byte-budgeted window with ACKs**, not one ACK per chunk ("One ACK round
    trip per chunk stalls sync on high-latency links", line 29);
  - every variable-size field counts toward the byte budget (lines 18, 38);
  - **coalesce output**: output that arrives soon after an emission waits and goes in one batch
    (`Manager.ts:144-145`).
- Replay lessons from `apps/server/src/terminal/Manager.ts`:
  - never cut the replay buffer inside an escape sequence (line 1186);
  - replay starts from a known parser state at the first kept byte (line 1043), with mode resets
    for the alt screen and Kitty keyboard stacks (lines 1256-1277);
  - strip `TMUX`/`STY`/`ZELLIJ` env vars from spawned shells (lines 134-135);
  - detect the foreground process via `/proc/<pid>/stat` field 8 to show "running: cargo test"
    (line 915).
- Client renderer: T3 dropped xterm.js for **libghostty-vt compiled to wasm + a Canvas 2D
  renderer** (`apps/web/src/terminal/ghostty/README.md`), with the same C ABI on Android. In
  tandem the daemon is Rust, so a stronger option is to **run the VT state machine in the daemon**
  (`alacritty_terminal` or libghostty-vt via FFI) and send screen diffs. Reconnect and phone
  viewing then become cheap (no replay of 8 MiB) and every client sees the same screen.
  A fallback: xterm.js + WebGL addon in the webview. Decide in the terminal doc.
- Keys: `Ctrl+B` is left alone inside terminals so tmux keeps its prefix
  (`docs/user/keybindings.md#reserved-and-platform-shortcuts`). Every global shortcut needs a
  `!terminalFocus` guard.
- Dev-server detection: the thread details card lists ports opened by the thread's terminals or
  agent, with "open in browser" and "Stop" (`apps/server/src/preview/PortScanner.ts`).
  **P1 and very useful over SSH**: tandem can add an SSH port-forward automatically.

### 3.8 Preview browser (P2)

T3 has a full in-app browser: profiles, viewports, element picker into composer chips,
annotations, recordings, "Take control", and agent tools `preview_open/navigate/act/snapshot/
evaluate/recording_*` (`docs/user/browser.md`, `mcp/toolkits/preview`). Remote tabs stream from a
headless Chromium on the host (~120 MB download). This is 9.5k server lines and a steady source
of bugs (#16567, #23936, #16901, #23139 are all preview hangs or desyncs). **Skip for v1**; agents
can use Playwright MCP. P1 stand-in: port detection + SSH tunnel + open in the system browser.

### 3.9 HTML visual replies (P1) and MCP Apps (P2)

- `html_render` is a daemon MCP tool. The agent writes self-contained HTML; the server checks it,
  **inlines local images after checking their bytes** ("Validate bytes, not filenames, so renamed
  files or symlinks cannot inline secrets", `apps/server/src/htmlRender/HtmlRender.ts:301`), checks
  it in headless Chrome, and publishes it as a sandboxed `text/html` asset (`HtmlRender.ts:598`).
  The client shows it in a sandboxed iframe that follows light/dark; private-IP fetches are
  blocked.
- MCP Apps: tool calls from servers that support `ext-apps` render a UI under the call. T3 asks
  before an app runs non-read-only tools, posts to the thread, opens links or saves files, and
  enforces hidden-tool limits on the server (`apps/server/src/mcpApps/McpAppRequests.ts:139`).
  Apps can only be used while the thread's session is live.
- Tandem: `html_render` is cheap and good for phone viewing (charts or diagrams instead of ASCII).
  Serve renders from a separate origin (or `sandbox` without `allow-same-origin`) so a render
  cannot read the session.

### 3.10 MCP across harnesses (P0) - the multi-account requirement lives here

T3's approach:
- User MCP servers sit in `<t3-home>/userdata/settings.json` under `mcpServers` (Claude-style
  JSON); `${VAR}` expansion; secrets are saved by an agent via a private card and stored
  outside the file (`"valueRedacted": true`) (`docs/user/tools.md`). Per-project overrides in
  `projectSettingsOverrides`; per-thread `toolOverrides`.
- At session start the daemon **translates the list into each harness's own config**: Claude
  gets `mcpServers` in the SDK query options (`ClaudeAdapterV2.ts:2948-2990`), Codex gets its
  config, ACP agents get `mcpServers` in `session/new` (with a stdio bridge for agents that only
  speak stdio, `apps/server/src/mcp/AcpMcpStdioBridge.ts`). The harness's own config is never
  edited.
- OAuth MCP servers: "the first agent session that uses one shows a notice with a **Sign in**
  button", and **the credential stays in the agent's own store**
  (`apps/server/src/mcpApps/McpSignIn.ts:20-21`). So N accounts means N sign-ins per connector.
  On top of that, plugin MCP servers authenticated in a terminal `claude` session break inside T3
  (#20374, #19471, #5605).

Tandem recommendation (core differentiator):
- **The daemon is the MCP client for every remote/OAuth server** (an MCP gateway). It does the
  OAuth flow once, stores tokens in the daemon's encrypted store (keyed by server, not by harness
  account), refreshes them, and offers each harness session **one local Streamable-HTTP MCP
  endpoint per session** (bearer-token-scoped, like T3's `t3-code` server) that multiplexes the
  user's servers with namespaced tools. Every harness and every account then shares one sign-in.
- Stdio MCP servers: start them once per (server, workspace) in the daemon and share them, or per
  session if the server keeps per-session state. Make this configurable per server.
- Keep T3's rules: name validation (`^[a-z][a-z0-9_-]{0,47}$`), missing env var means the
  server is left out with a logged reason, and `enabled: false`.
- Pre-approve the daemon's own read-only tools; do **not** pre-approve user servers ("full access
  already skips the prompt, so an allow rule would only bypass the modes that ask",
  `ClaudeAdapterV2.ts:2964-2966`).
- Long-running daemon tools (such as `request_secret`) need a long tool timeout. T3 sets 65 min
  for Claude because Claude's default MCP timeout is 60 s (`ClaudeAdapterV2.ts:2942-2943`).

### 3.11 Daemon MCP tools for agents (P0 small set)

T3 exposes about 90 tools (`apps/server/src/mcp/toolkits/*/tools.ts`, e.g. `delegate_task`,
`task_status`, `task_cancel`, `t3_thread_launch/send/read/wait/search`, `html_render`,
`request_secret`, `link_pull_request`, `watch_pull_request`, `schedule_task`, `preview_*`,
`device_*`, `t3_worktree_handoff`, `send_to_user`, `t3_submit_output`). Per-session bearer
tokens expire after 24 h idle, measured as the larger of wall-clock and monotonic elapsed time
(`McpSessionRegistry.ts:69-82`).

Pitfalls: Antigravity dropped every T3 tool whose description or schema was over 1,280 bytes,
including `delegate_task` (#38123). A numeric enum in `t3_theme_set` broke every Gemini turn
(#36508). OpenCode's Code Mode wrapped calls so `html_render` never showed (#16745). **Keep tool
schemas small, plain JSON Schema (string enums, no unions), and few.** Tandem P0 set:
`thread_read` (for handoff history), `request_secret`, `html_render`, `delegate_task`,
`task_status`, `task_cancel`. More later.

### 3.12 Subagents and delegation (native display P0, cross-harness delegate P1)

- Two kinds (`docs/user/subagents.md`): **provider-native** subagents (Claude Task, Codex
  sub-agents) shown read-only, with their approvals surfaced in the parent tagged with the
  subagent's name; and **delegated** children started by `delegate_task`. A delegated child is a
  real thread with its own composer and can use another harness, model or account, an isolated
  worktree, or a linked machine.
- `delegate_task` contract (`mcp/toolkits/orchestrator/tools.ts:92-104`): "Start one child agent
  with only `task`. No parent history. Separate checkout or PR per child: `isolation:'worktree'`.
  Keep `taskId` for `task_status` and `task_cancel`." `orchestrator_capabilities` lists the
  providers/models/modes a child can use. Completion **wakes the parent** with a message; the
  parent should not poll.
- A child can never exceed the parent's permission mode. Stopping the parent stops its children.
  Children cannot watch PRs.
- `@opus` / `@opus:opencode` model chips in the prompt tell the agent which model to delegate to
  without changing the thread's model (`docs/user/composer.md`). That is how "Claude hands this to
  Codex" works in practice.
- Pitfalls:
  - #15082: a child waiting on approval or a question **never told its parent**, the parent turn
    had ended, and the child waited forever. Child threads were hidden, so nothing was visible.
    Tandem: a child's pending request must (a) roll up to the parent's status (the parent shows
    "child needs you"), (b) send a push (#24053: no push for a waiting subagent), (c) be
    answerable inline in the parent (T3 later added `ChildThreadApprovals.tsx`).
  - #21895: steering a Claude thread with `priority: "now"` **cancels the running tool**, and
    Claude reports "The user doesn't want to take this action right now". Agent-to-agent messages
    must queue until a tool boundary on Claude; only a human's explicit steer may interrupt.
  - #21837: a follow-up finished while nested work was still running, and the final result was
    lost. A turn with live children is not done (`task_status` has `waiting_for_children`).
  - #27004/#30329: cross-machine and cross-project delegation hid children from the sidebar.
    Show children in a lineage tree under the parent.

### 3.13 Permission modes and approvals (P0)

Wire formats worth copying exactly (`packages/contracts/src/providerPolicy.ts`):

```text
RuntimeMode           = "approval-required" | "auto-accept-edits" | "auto" | "full-access"   (ranked 0..3)
InteractionMode       = "default" | "plan"
ProviderRequestKind   = "command" | "file-read" | "file-change" | "mcp-elicitation" | "permission"
ApprovalDecision      = "accept" | "acceptForSession" | "acceptAlways" | "decline" | "cancel"
FullAccessOverride    = "ask_rule" | "provider_check"   // why an approval appeared under full access
ApprovalOption        = { decision, label, warning? }   // harness-specific option labels
UserInputAnswers      = Record<questionId, unknown>, plus attachmentsByQuestionId
```

- UI labels: Supervised / Auto-accept edits / Auto / Full access. T3 defaults new threads to
  **full-access** (`DEFAULT_RUNTIME_MODE`, line 32). For a multiplayer product tandem should
  default to Auto or Supervised **when a non-owner member is present**.
- `isRuntimeModeAbove(mode, ceiling)` caps children, guests, policy and outside agents (line 41).
- UX details to copy:
  - approvals and questions are **always shown**, even in Zen mode (`docs/user/activity-log.md`);
  - while an approval is pending, **typing a reply declines it and sends the text as feedback**
    (`docs/user/permission-modes.md`, Claude);
  - question answers can carry files and images, with drafts kept per question
    (`docs/user/question-attachments.md`);
  - each harness falls back to Supervised when it lacks a mode (OpenCode has no Auto; fx has no
    auto-accept-edits). Show the mode actually in effect, not the one requested.
- Latency pitfall (#695): Codex's "Auto" uses a second model to classify each tool call, which
  added a lot of latency. Label Auto as "slower, model-reviewed".
- Pitfall #11458 (open): OpenCode's Auto mode ignored the user's own OpenCode permission patterns
  and asked about every bash, MCP and webfetch call. #37298: Codex in Full access still asked
  about forced `rm` under granular approvals. Mapping a mode onto a harness must keep the user's
  own allow/deny rules (add to them, never replace them), and Full access must not ask for things
  the user's rules allow.

### 3.14 Activity log / transcript (P0)

- Work items appear as collapsible groups; running commands stream their last output; file edits
  have "Open diff" (`docs/user/activity-log.md`).
- Modes: Show all / Hide successful / Hide all / **Zen** (only the prompt and the final reply).
- Screen-reader status announcements and an optional status prefix in the window title.
- Pitfalls:
  - auto-scroll fought the user while they read (#3925, #20366 regression): stick to the bottom
    only when already near it, show "Jump to latest";
  - turn folding hid the real answer when a harness ended a turn with a short progress note
    (#8879): never fold the last assistant message;
  - "Context window indicator hidden by default" got many complaints (#9352, #33639): show
    context % by default.

### 3.15 Composer (P0 subset)

T3 features (`docs/user/composer.md`):
- Live Markdown rich text (tiptap, `ComposerPromptEditorTiptap.tsx`); the agent gets the exact
  Markdown typed. Max 120,000 characters.
- **Pastes of 32 KiB or more become a text-file attachment** (`mod+shift+v` pastes inline). P0,
  cheap and protects context.
- Attachments: up to 100 files; images up to 10 MiB each and 80 MiB total; HEIC converted;
  others up to 50 MiB; **uploads start as soon as a file is attached**, and sending waits for
  them. Local folders are passed by path, not uploaded.
- **Queue vs Steer** while a turn runs (user default + `mod+Enter` does the other one;
  `mod+shift+Enter` steers the oldest queued message). Queued messages are kept on the server and
  can be edited, sent now or removed. Slash commands wait for the turn to end. #231 (26 comments)
  shows users want this. **P0.**
- `ArrowUp` in an empty composer recalls earlier prompts. P0, cheap.
- Prompt stash (`mod+s`), cite-from-assistant-text chips, suggested next prompt: P1/P2.
- Context chips: files, terminal excerpts, diff comments, preview annotations, `#PR`, `@thread`
  (sent as a reference that the agent reads on demand with `thread_read`), `@project` (path),
  `@model`. P0: files, diff comments, terminal excerpt, `@thread`. Rest P1.
- Mobile keeps local copies of draft attachments, queues messages offline and resumes uploads on
  reconnect; drafts survive app restarts (`docs/user/composer.md#queue-messages-offline-on-mobile`).
  **P0 for the tandem phone app**: the phone is often offline.
- Recommendation for Solid: use a ProseMirror- or Lexical-based editor (tiptap core works without
  React) and keep chip semantics in a plain document model that is shared with mobile.

### 3.16 `/` commands and `$` skills (P0)

- `/` lists harness commands and tandem commands; `$` lists skills. Harness commands must start
  the message; tandem commands and `$skills` can appear on any line (`docs/user/composer.md`).
- Built-in commands seen: `/model`, `/side`, `/btw`, `/clear` (new harness session in the same
  thread with a "New session" divider), `/compact`, `/goal`, `/usage-limits`, `/new`
  (`apps/web/src/components/chat/useComposerMenuItems.ts:273-300`).
- Discovery: Codex uses the app-server's `skills/list` with `cwds` and a `forceReload`
  (`apps/server/src/provider/CodexProvider.ts:777,895,966`) plus a file-change notification. For
  Claude, T3 **re-implements Claude's plugin, skill and settings resolution by parsing files**
  (`provider/Drivers/ClaudeSkills.ts`: YAML 1.1 quirks, plugin marketplaces, claude.ai-synced
  plugin folders, precedence). This caused a long line of bugs: #2736 (zero skills), #3040,
  #5622 (plugin skills missing), #6449 (startup dir instead of project), #1283 (CLAUDE.md and
  skills not loaded).
- Claude only expands **one** skill per message, and only when `/name` starts a text block
  (`ClaudeSkillDispatch.ts:3-6`). T3 rewrites the prompt so the last skill is a final
  `/name ...` text block and the others fall back to their raw file.
- Tandem: **ask the harness for its command and skill list** (the Claude SDK init message
  `slash_commands`/`skills` and `supportedCommands()`; Codex `skills/list`; ACP
  `available_commands_update`). Cache it per (account, cwd), refresh on a file watch. Only
  parse files as a fallback.
- Show skills from the **thread's** cwd and account, not the daemon's startup directory (#6449).

### 3.17 Model picker, accounts, switching mid-thread (P0 / P1)

- Picker: `mod+shift+m`; a provider list on the left (`mod+shift+up/down` changes provider),
  search, effort levels on the right (`mod+shift+e`); a separate host picker (`mod+shift+h`)
  (`docs/user/keybindings.md`, `ProviderModelPicker.tsx`, `ModelPickerSidebar.tsx`,
  `TraitsPicker.tsx`). Custom models and renaming per server (`providerInstances.<id>.config.customModels`).
- Accounts = "provider instances" (`providerInstances` map with `driver` + `config`), several per
  driver. T3 **refuses automatic account rotation** to avoid provider ToS problems
  (`docs/user/faq.md`: "intentionally does not include an automatic multi-account switcher").
  Tandem should copy this stance: switching is an explicit user action. At most a "limit hit on A
  -> switch to B?" prompt.
- Switching inside the same harness keeps the native session. Switching harness or account (when
  a native resume is not possible) uses a **portable handoff**: a budgeted history is put into the
  new session's first prompt (`docs/user/portable-handoffs.md`): default 16,000 tokens
  (`T3CODE_CONTEXT_HANDOFF_TOKEN_CAP`, range 1,024-64,000). It favours the original request, the
  most recent turns and command outcomes; never shortens the new prompt; leaves out reasoning,
  raw tool state and attachments; and points to the rest so the agent can fetch it with the
  thread-reading tool. Fallback estimates: 128k window, reserve the larger of 16k and 25%,
  1 token per UTF-8 byte, 8,192 tokens per image.
- Pitfalls:
  - #18762: a thread's account choice was client-local draft state, so another device sent with
    the old account. **The account and model selection belongs to the thread on the daemon** and
    is broadcast to every client.
  - #8259: two Codex instances sharing one session store left a thread stuck with "already has an
    active writer". Each account needs its own session store, or a lease that is released when
    switching.
  - #5817, #14325: Codex shadow homes broke when Codex added a new top-level file
    (`queue_1.sqlite`), and symlinks need Developer Mode on Windows. Generate the account home
    from an allowlist of shared items and isolate everything else by default.
  - #6022: three Claude accounts on macOS Keychain had their OAuth entries emptied after updates.
    On Linux devboxes use file credentials per `CLAUDE_CONFIG_DIR`; never let two processes
    refresh the same credential at once (take a lock per account).

### 3.18 Usage and limits across accounts (P1)

- Limits page pools subscription windows per account and removes duplicates when the same account
  is signed in on several machines (`docs/user/usage.md`). A thread-details row and
  `/usage-limits` show the current model's snapshot without starting a turn.
- Sources: Claude via the SDK `get_usage` control request (`provider/claudeUsageLimits.ts`), plus
  `api/oauth/usage` for reset credits (`provider/claudeResetCredits.ts:216`); Codex via the
  app-server's rate-limit snapshots (`provider/codexUsageLimits.ts`). When a proxy strips the
  snapshot, the reset is parsed from Codex's error text in Codex's local time
  (`codexUsageLimits.ts:220-248`). Generic HTTP quota source schema (copy it):

  ```json
  {"version":1,"accounts":[{"id":"primary","label":"My plan","providerInstanceId":"work-codex",
    "windows":[{"id":"weekly","kind":"weekly","label":"Weekly","usedPercent":35,"resetsAt":"2026-12-01T00:00:00Z"}]}]}
  ```
  `kind` is one of `session | weekly | monthly | other`.
- **Limit hit UX**: the thread shows "Limited". Options are "Resume at reset" and "Snooze until
  reset", or automatic defaults (`docs/user/thread-sidebar.md#usage-limits-subagents-and-thread-details`).
  P0-lite: show the limit and reset time, plus "Resume at reset" and "switch account" buttons.
- Token/cost history: scans each harness's local transcripts, keeps 92 days, prices at API-
  equivalent rates (`apps/server/src/usage/*`, 4.5k lines). P2. Ask permission before reading
  harness history (T3 asks per agent).
- Phone widget for subscription usage (`apps/mobile/src/widgets/SubscriptionUsage*.tsx`). P2.

### 3.19 Notifications (P0)

- Desktop/web: OS notification + sound + dock/tab badge for **input needed** and **completion**
  (`apps/web/src/components/ThreadNotificationCoordinator.logic.ts:6`). Details to copy: no
  notification on first sighting, for archived or snoozed threads, or for stopped runs (line 97);
  a 5 s grace period after a background "progress wake" before announcing completion (lines 21-22);
  Windows toast tags limited to 73 characters (`threadNotifications.ts:28`).
- Mobile push: the host publishes per-thread **activity state** to the relay; the relay sends
  APNs/FCM. Phases (`packages/contracts/src/relay.ts:22-30`):
  `starting | running | waiting_for_approval | waiting_for_input | completed | failed | stale`.
  Per-device preferences: `notifyOnApproval`, `notifyOnInput`, `notifyOnCompletion`,
  `notifyOnFailure`, `liveActivitiesEnabled`. Payload: `threadTitle`, `projectTitle`, `headline`,
  `detail`, `modelTitle`, `deepLink` (lines 119-131), in plaintext to the relay.
- Correctness rules from `apps/server/src/relay/AgentAwarenessRelay.ts`: unsettling must not
  re-alert a dismissed result (110); a child's repeated request is still a new wait and must
  reach the phone (179-180); a lost final state is retried until it lands (210); confirm a
  completion before alerting, because a run can end just before its continuation starts
  (632-633); a waiting subagent republishes its top-level thread (406).
- Ordinary alerts are muted while the app is in the foreground. Viewing on another device does
  **not** silence the phone (`docs/user/mobile-notifications.md`). Tandem can do better: suppress
  the push if the same user acknowledged the item on another device within N seconds.
- Tandem: the relay gets an **opaque push** (`{deviceToken, ciphertext, collapseKey}`). The phone
  decrypts with its device key in a Notification Service Extension (iOS) or in the FCM data
  handler (Android) to show the title and headline. The relay can see that a push happened but
  not its content.

### 3.20 Guest links and multiplayer (P0, larger than T3)

What T3 has (`packages/contracts/src/guestShare.ts`, `docs/user/guest-links.md`):
- One link, **one browser, 24 h TTL**, needs T3 Connect. The guest sees messages, replies,
  reasoning, plans, questions and command output, but not diffs, files, model switching, forking,
  reverting or answering approvals.
- Guest messages are **proposals**: limit 3 pending, 4,000 characters, 4 files / 10 MB each, and
  20 MB pending in total. The owner chooses Send (it runs in the thread's current mode) or Dismiss.
- The guest's name goes into the agent's attribution line, so it is limited to one line and
  bidi/control characters are rejected (`guestShare.ts:96-99`). **Copy this.**
- Credentials are derived from the share id with a server key and never stored (lines 9-13).

Tandem design (from T3's limits and the multiplayer goal):
- Roles per thread (or project): `owner`, `driver` (send, answer approvals up to a mode ceiling),
  `commenter` (propose messages that the owner or a driver approves; T3's guest model), `viewer`.
  Use T3's scope vocabulary for capabilities: `orchestration:read/operate`, `terminal:read/operate`,
  `filesystem:read/write`, `source-control:write`, `providers:manage`, `access:write`
  (`packages/contracts/src/auth.ts:31-50`, `clientRpcPermissions.ts`).
- Messages carry the **author** (shown in the transcript and passed to the agent as
  "[from: Alice]"), so the agent knows who asked.
- Presence (who is viewing, who is typing), a per-member read position, and **one approval
  answer wins** (first answer commits; others see "approved by Alice").
- Guests on plain web over the E2E relay; invites can expire, be revoked and be limited to one
  thread. Default guest scope: viewer + commenter, no terminal input, no file browser, unless
  the owner widens it.
- Show a clear "shared, N people watching" banner. Anything the agent printed (env dumps, keys)
  is visible to every member (T3 warns about this too).

### 3.21 Keybindings and command palette (P0 palette, P1 user file)

- `keybindings.json` is an array of `{key, command, when?}`; the last match wins; `when` uses
  context keys (`terminalFocus`, `terminalOpen`, `previewFocus`, `rightPanelOpen`,
  `modelPickerOpen`, `composerFocus`, `turnRunning`, `composerEmpty`, `editableFocus`, `isWeb`,
  `isDesktop`) with `! && || ()`. Unknown keys are false. New defaults are merged without
  overwriting the user's (`docs/user/keybindings.md`, `apps/server/src/keybindings.ts`). Project
  actions bind as `script.<id>.run`.
- Defaults worth copying: `mod+k` palette (searches thread titles, branches, PRs and **message
  contents**); `mod+shift+m/e/a/x/g/h` pickers; `mod+u` usage; `mod+[`/`mod+]` history;
  `mod+shift+t` reopen closed panel; `mod+1..9` thread jump (desktop only by default, so browser
  tabs are not taken over); hold `Cmd+Q` 1.2 s to quit.
- iPad/Android hardware keyboards: `Cmd+1-9`, `Cmd+K`, Return sends.

### 3.22 Project config file (P1)

`t3.json` fields (`docs/user/t3-json.md`): `iconPath`, `defaultThreadEnvMode`,
`worktreeSubmodules` (`recursive|top-level|none`), `worktreeSparsePatternsPath`,
`ignoreRepositories`, `worktreeLayout {create, remove}` (custom scripts; **the exact command
strings must be approved once per environment, and the approval is invalidated if the string
changes**; agents can never approve them, `docs/user/multi-repo-projects.md#command-approval-and-security`),
and `scripts[]` (up to 50: `name`, `command`, `icon`, `runOnWorktreeCreate`, `async`,
`stopOnSettle`, `runOnSettle`, `previewUrl`, `autoOpenPreview`). Tandem: same fields in
`.tandem/config.toml` (or `tandem.json`), with a published JSON Schema. Approval of repo-supplied
commands is required, because a cloned repo is untrusted.

### 3.23 Workflows, scheduled tasks, webhooks (P2)

- Scheduled tasks: once / recurring / on webhook; destination "new thread each run" / "one
  thread, continue" / "one thread, fresh session". Webhook prompt placeholders `{{body.path}}`;
  **untrusted input is wrapped in `<webhook-data-...>` tags and `$`/`@`/leading `/` are
  neutralised** so payloads cannot call skills or commands; HMAC verification; dedupe key (7 days);
  coalesce window 10-3600 s; filters (`docs/user/project-settings.md`). The anti-injection rules
  are worth copying if this is built.
- Workflows: durable Effect-TS scripts in `~/.t3/workflows/*.ts` with `step`, `ask` (human
  approval with choices), `within(pool, {limit})`, triggers, and checkpointed steps
  (`docs/user/workflows.md`, 9k lines in `apps/server/src/workflows`). Not v1 scope for tandem;
  if ever built, use a small embedded language (or WASM components) rather than a TypeScript
  runtime in a Rust daemon.
- Pitfall #16183: scheduled tasks that start fresh threads always branched from `main` and failed
  in repos without one. Use the repo's default branch.

### 3.24 Triage (P1)

The command palette's "Triage an issue" opens a no-project thread with a playbook. The agent
reads local logs/state, inspects the source for the installed version, checks known issues, and
drafts a GitHub issue; it asks before fixing or posting (`apps/server/src/triage/*`,
`docs/user/triage.md`). CLI fallback `t3 triage --agent codex`. Cheap and well liked. Tandem:
`tandem triage` + palette entry, with a redaction pass over logs before the agent sees them.

### 3.25 Issue trackers and source-control hosts (P2)

T3 supports 9 git hosts and Linear/Jira natively (`packages/source-control-*`,
`packages/issue-tracker-*`, `apps/server/src/issue/*`), with a PR review page, review guides
written by an agent, stack merge/rebase, and PR watching that polls every 2 minutes and wakes the
agent on failed or passed checks, new comments, conflicts or merge (`docs/user/source-control.md`).
This is a large share of T3's code. Tandem v1: GitHub through the `gh` CLI for PR creation and
linking; **PR watching is the one piece worth doing in P1** (it keeps agents useful
while the user is away). Leave issue trackers to their MCP servers.

Pitfall #25160: `watch_pull_request` stopped silently on merge, so agents never checked that the
merge queue landed. Always send a final wake with the terminal state.

### 3.26 Secrets (P1)

`request_secret` shows a private card. The value never enters chat history; for daemon tools it
is passed directly, and for shell use it is written to a private temp file readable for about
24 h (`docs/user/secrets.md`, `apps/server/src/secrets/SecretRequests.ts`). Credential fields in
settings take either a value or an `op://vault/item/field` reference. Tandem: same card; store in
the daemon's encrypted store; also redact known secret values from transcript output before it
leaves the daemon (relay, guests, push).

### 3.27 Prompt links (P1)

`/new?prompt=&repo=&provider=&model=&pr=`; prompt up to 8,000 characters; **links never
auto-send** or change mode, branch or worktree; invisible characters (zero-width, tag
characters) are stripped with a warning (`docs/user/prompt-links.md`). Copy these rules for
`tandem://new?...` and `https://<relay>/new?...`.

---

## 4. The phone app (what T3's mobile does)

T3 mobile is **Expo / React Native with 12 custom native modules** (`apps/mobile/modules/`:
`t3-terminal`, `t3-review-diff`, `t3-composer-editor`, `t3-web-socket`, `t3-highlights`,
`t3-source-text`, `t3-agent-notifications`, `t3-subscription-widget`, `t3-preview-tunnel`,
`t3-voice-transcription`, `t3-native-controls`, `t3-widget-expiry`). They wrote native modules for
exactly the parts that were too slow in JS: terminal, diff, composer editor, websocket and code
highlighting. **This is a warning for Tauri mobile (a webview)**: plan for virtualized lists and
worker-based highlighting from day one, and keep terminal and diff rendering cheap (server-side
VT + canvas; server-computed hunks).

Feature folders (`apps/mobile/src/features/`): `threads` (composer, `PendingApprovalCard.tsx`,
`PendingUserInputCard.tsx`, `ChildThreadApprovals.tsx`, `ThreadQueueControl.tsx`,
`ComposerQueuedEdit.tsx`, `SubagentStopButton.tsx`, `ComposerUsageLimits.tsx`), `review` + `diffs`
(native diff with line selection and review comments), `terminal`, `browser` (streamed preview),
`pull-requests` (cached offline; "Work on PR" starts a worktree thread), `issues`, `usage`,
`workflows`, `triage`, `voice-input`, `sharing` (share sheet into the composer), `connection` /
`cloud` (pairing, T3 Connect, DPoP tokens `cloud/dpop.ts`, device approval), `agent-awareness`
(push registration, Live Activities, notification deep links), `archive`, `settings`, `shortcuts`
(hardware keyboard). Widgets: Agent Activity and Subscription Usage (`src/widgets/`).

Tandem phone P0 (remote control):
1. Thread list across machines with status badges (working / needs approval / needs input /
   done / failed), sorted by "needs you" first.
2. Thread view: streamed transcript (virtualized), collapsed activity groups.
3. **Approve / decline / answer questions** inline (with "approve for session"), and approvals
   from child threads in the parent.
4. Composer: text, photo/file attach, `/` and `$` menus, queue vs steer, **Stop**, model/account
   and permission-mode pickers. Offline queue with local attachment copies.
5. Push for approval / input / done / failed, deep-linking to the item. Long-press or actionable
   notification buttons "Approve" / "Decline" for simple command approvals are a strong addition
   T3 lacks (needs care: show the full command and require device unlock).
6. Turn diff (read-only) with review comments into the composer.
7. Join a shared thread as a member (multiplayer works on the phone too).

P1: terminal view (read and type), PR list, usage limits, share sheet. P2: Live Activities,
widgets, preview browser, voice.

---

## 5. T3 design mistakes and complaints to avoid (from issues)

| Issue | What went wrong | Tandem rule |
|---|---|---|
| #7338 (81 comments) "Extremely high usage" | T3 kills and `--resume`s the Claude CLI on Esc, model or option change, 30-min idle and restart. Claude puts `git status` inside the cached prefix, so every resume rebilled the whole thread as cache writes (anthropics/claude-code#78720). | **One long-lived harness process per thread.** Interrupt with the protocol's interrupt, not a kill. Change model with an in-session `set_model` where supported. No idle reaping by default. |
| #695 slower than Codex | Token-by-token streaming created around 370x more events; Codex Auto adds a review-model call per tool. | Coalesce deltas (e.g. 16-33 ms frames) on the daemon; persist at item boundaries; label Auto's cost. |
| #15707 fsync stall | Each stream delta was persisted as an event; 156 ms fsync made keepalives fail and clients drop. | Write-behind batching; keepalive on its own task, never blocked by storage; SQLite WAL + `synchronous=NORMAL`. |
| #17845 delete keeps data | Delete said "permanently clears", but event-sourced rows stayed. | Real deletion (plus `VACUUM`/compaction) or honest wording. |
| #14871 V1 to V2 migration | A rewrite of the orchestrator lost checkpoints, tool activity and approval history for old threads. | Version the event schema from day one; keep upcasters. |
| #27443 empty thread view | Subscribe-before-create read as "deleted". | Client-chosen ids; "pending" is a state. |
| #2256 context forgotten after idle | A new session started without history after the old one expired. | When a native resume fails, fall back to a portable handoff automatically and say so in the transcript. |
| #17467 stale Claude thread ran `/compact` first | An automatic action ran on the user's send. | Never run hidden turns before the user's message without consent; idle compaction is opt-in. |
| #18762 account choice not synced | Draft-local selection. | Selection is thread state on the daemon. |
| #8259 / #5817 / #14325 / #6022 | Account isolation by shared stores, symlinked shadow homes, Keychain races. | Separate home per account built from an allowlist; a lock per account for credential refresh. |
| #20374 / #19471 / #5605 plugin MCP lost | The harness's own MCP clients flaked on reconnect or re-auth. | Daemon-owned MCP gateway with reconnect; the harness talks to a stable local endpoint. |
| #38123 / #36508 / #16745 | Tool schemas too large or unusual for some harnesses. | Small schemas, string enums, a harness compatibility test suite. |
| #15082 / #24053 / #21837 / #21895 | Delegated children blocked silently, no push, results lost, steers cancelled tools. | Child status rolls up; push for children; "done" only when the tree is done; agent messages wait for tool boundaries. |
| #3925 / #20366 auto-scroll | The view jumped back to the bottom while the user read. | Sticky only when near the bottom. |
| #9352 / #33639 context indicator hidden | A useful indicator was turned off by default. | Show context % and limits by default. |
| #4123 / #1397 telemetry | Telemetry was on with no opt-out. | Opt-in telemetry; local OTLP export only. |
| #26227 checkpoint never converges | Fixed 30 s git timeout on huge workspaces. | Size-aware capture, skip with notice, clean up temp object dirs. |
| #22820 / #5749 / #6097 | Several server instances (background service vs desktop-launched) fought over one database. | One daemon per user, enforced by a lock file plus a socket; clients never start a second daemon. |
| #16810 / #3746 relay 504 / "failed to connect" | Opaque connection errors. | Connection diagnostics with a trace id shown in the UI (T3 added `ConnectionTraceId.tsx`). |

---

## 6. Recommendation for tandem

### 6.1 P0 feature set (first usable version)

1. **Daemon-owned threads**: projects, threads (client-generated ids), scratch threads, pin and
   archive, palette search over titles and message text. Selection (harness, account, model,
   effort, mode) is daemon state broadcast to all clients.
2. **Harness sessions** for Claude (Agent SDK or `--input-format stream-json`), Codex
   (app-server), and ACP agents. **One long-lived process per active thread**; interrupt, never
   kill; in-session model change where supported.
3. **Accounts**: N accounts per harness, each with an isolated home (Claude `CLAUDE_CONFIG_DIR`,
   Codex `CODEX_HOME` built from an allowlist), an explicit per-thread choice, no automatic
   rotation, a lock per account for credential refresh.
4. **MCP gateway in the daemon**: one OAuth sign-in per server shared by all accounts and
   harnesses; one session-scoped local HTTP endpoint per harness session; plus the daemon's own
   tools (`thread_read`, `request_secret`, `html_render`, `delegate_task`, `task_status`,
   `task_cancel`).
5. **Transcript**: streamed, virtualized, frame-coalesced; activity groups (show all / hide
   successful); sticky-bottom scrolling; context % visible; native subagents shown read-only.
6. **Approvals and questions**: T3's enums (section 3.13); typing declines with feedback; child
   approvals surface in the parent; one answer wins across members and devices.
7. **Composer**: Markdown text, attachments uploaded at once, paste of 32 KiB or more becomes a
   file, `/` commands and `$` skills from the harness's own discovery, queue vs steer (server-
   side queue), Stop, prompt recall, chips for file / diff comment / terminal excerpt / `@thread`.
8. **Worktree per thread** (single repo), setup script hook (`runOnWorktreeCreate`), shared-
   checkout guard, branch naming with a configurable prefix.
9. **Per-turn checkpoints** (scratch index + private refs, authored-path filter) and a **diff
   pane** (turn / uncommitted / branch) with **line comments into the composer**.
10. **Terminal drawer**: daemon PTY, VT state kept in the daemon, byte-windowed flow control,
    reconnect without heavy replay.
11. **Notifications**: desktop OS notifications plus badge; phone push via the relay with
    encrypted payloads; phases `starting | running | waiting_for_approval | waiting_for_input |
    completed | failed | stale`.
12. **Phone app**: list, transcript, approve and answer, prompt with attachments, stop,
    model/mode picker, offline queue, turn diff viewer.
13. **Multiplayer invite**: roles (owner, driver, commenter, viewer), authored messages,
    presence, invite links with expiry and revoke, guests on plain web via the E2E relay. Guest
    names limited to one line with no bidi controls.
14. **Thread titles** from a cheap model; light/dark theme; fixed default shortcuts and the
    palette.
15. When a usage limit is hit: show the reset time with "Resume at reset" and "Switch account".

### 6.2 P1

Commit / push / PR (stacked actions, `expectedBranch` guard, push-hook approval, AI messages);
rewind / edit-from-here / fork; cross-harness `delegate_task` with `@model` chips and lineage
tree; portable handoff (16k-token default budget) when switching harness or account; usage
limits page across accounts (Claude `get_usage`, Codex rate-limit snapshots, HTTP quota source
schema); settle / snooze / Working section / auto-settle / undo toast; side chats; `/goal`
pass-through; `html_render` visual replies; project config file + actions + port detection with
automatic SSH forward; worktree storage cleanup; PR watching via `gh`; `request_secret`; prompt
links; triage; session import from existing Claude/Codex history; user `keybindings.json` with
`when`; find in thread and diff; "same prompt, several models".

### 6.3 P2 / skip

Built-in preview browser and agent browser tools, MCP Apps, PR review page and review guides,
9 git hosts, native issue trackers, workflows engine, scheduled tasks/webhooks, devices, voice,
linked environments and thread moves between machines, enterprise managed policy, Live
Activities and widgets, cost history, theme import.

### 6.4 Wire-level decisions to lock in now

- Enums from section 3.13 (runtime mode, interaction mode, request kind, approval decision,
  full-access override reason), and push phase from section 3.19, as the shared Rust/TS schema
  (generate TS from Rust types, e.g. `ts-rs`/`specta`, so the Solid UI and the phone share them).
- Every mutating RPC names a **capability scope** (T3's list, `packages/contracts/src/auth.ts:31-50`).
  The server checks all of them; the client checks too, only for UX
  (`clientRpcPermissions.ts:20`: "Incremental client enforcement; the server still authorizes
  every request").
- Messages carry `authorId` and `authorKind` (`human | agent | guest | system`) from day one
  (multiplayer and agent-to-agent steering both need it).
- A thread item stream with stable item ids and an append/patch model (`item.started`,
  `item.delta` coalesced, `item.completed`) so clients can resume from a cursor after reconnect;
  persist only completed items plus periodic snapshots of in-flight ones.
- A checkpoint ref namespace `refs/tandem/checkpoints/<scope>/<ordinal>` with a scratch index,
  not touching the user's index or HEAD.
