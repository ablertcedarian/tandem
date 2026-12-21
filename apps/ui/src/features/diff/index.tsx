import { createEffect, createMemo, createResource, createSignal, For, Match, on, onCleanup, onMount, Show, Switch } from "solid-js";
import type { CheckpointInfo, Diff, DiffTarget } from "../../gen/proto";
import { addComposerChip, composerChips } from "../../shell/composer-chips";
import { registerPanel, type ThreadContext } from "../../shell/extensions";
import { RpcFailure } from "../../state/environment";
import type { Environment } from "../../state/environment";
import { Button, EmptyState, Icon, toast } from "../../ui";
import "./diff.css";
import { RevertDialog, WorktreeDialog } from "./git-actions";
import { Highlighter } from "./highlight";
import { buildRows, commentContext, languageOf, offsetsOf, ROW_HEIGHT, type Row, sidesOf, visibleRange } from "./model";

/**
 * Diff pane (SPEC §8): the thread's changes per turn, uncommitted, or against the branch base,
 * with hunks computed in the daemon, rows virtualized, highlighting in a worker, and line
 * comments that become composer chips.
 */

type Mode = "turn" | "uncommitted" | "branch";

const STATUS_LETTER = { added: "A", modified: "M", deleted: "D", renamed: "R" } as const;

/** Five dots for a file's balance of added and removed lines, most significant first. */
function statDots(additions: number, deletions: number): ("add" | "del" | "none")[] {
  const total = additions + deletions;
  if (total === 0) return ["none", "none", "none", "none", "none"];
  const lit = Math.min(5, Math.max(1, Math.ceil(Math.log10(total + 1) * 2)));
  let add = Math.round((additions / total) * lit);
  if (additions > 0 && add === 0) add = 1;
  if (deletions > 0 && add === lit && lit > 1) add = lit - 1;
  return Array.from({ length: 5 }, (_, i) => (i < add ? "add" : i < lit ? "del" : "none"));
}

function errorText(e: unknown): string {
  if (e instanceof RpcFailure && e.error.code === "unsupported") return "This thread is not in a project, so it has no diff.";
  return (e as Error).message;
}

/**
 * Highlight cache keys follow the diff object, not the selected tab: while a new target loads,
 * the previous diff is still on screen, and its lines must not be cached under the new name.
 */
const diffIds = new WeakMap<Diff, number>();
let nextDiffId = 0;
function diffId(d: Diff): number {
  let id = diffIds.get(d);
  if (id === undefined) diffIds.set(d, (id = ++nextDiffId));
  return id;
}

function DiffBody(props: { env: Environment; threadId: string; diff: Diff }) {
  const [collapsed, setCollapsed] = createSignal<ReadonlySet<number>>(new Set());
  const [editing, setEditing] = createSignal<string | null>(null);
  // Collapsed files are by index, so a different file list starts expanded.
  createEffect(
    on(
      () => props.diff.files.map((f) => f.path).join("\0"),
      () => setCollapsed(new Set<number>()),
      { defer: true },
    ),
  );
  const [draft, setDraft] = createSignal("");
  const rows = createMemo(() => buildRows(props.diff, { collapsed: collapsed(), editing: editing() }));
  const offsets = createMemo(() => offsetsOf(rows()));
  const [scrollTop, setScrollTop] = createSignal(0);
  const [height, setHeight] = createSignal(600);
  const range = createMemo(() => visibleRange(offsets(), scrollTop(), height()));
  const visible = createMemo(() => {
    const [a, b] = range();
    const out: number[] = [];
    for (let i = a; i < b; i++) out.push(i);
    return out;
  });
  const sides = createMemo(() => props.diff.files.map(sidesOf));
  const hl = new Highlighter();
  onCleanup(() => hl.dispose());
  createEffect(on(() => props.diff, () => hl.clear(), { defer: true }));
  const attached = createMemo(() => new Set(composerChips(props.env.id, props.threadId).map((c) => c.anchor)));

  let scroller!: HTMLDivElement;
  onMount(() => {
    const ro = new ResizeObserver(() => setHeight(scroller.clientHeight));
    ro.observe(scroller);
    setHeight(scroller.clientHeight);
    onCleanup(() => ro.disconnect());
  });

  const toggle = (file: number) =>
    setCollapsed((s) => {
      const n = new Set(s);
      if (n.has(file)) n.delete(file);
      else n.add(file);
      return n;
    });

  const submit = (row: Extract<Row, { kind: "line" }>) => {
    const text = draft().trim();
    if (!text) return;
    const file = props.diff.files[row.file]!;
    const lineNo = (row.side === "old" ? row.oldNo : row.newNo) ?? 0;
    addComposerChip(props.env.id, props.threadId, {
      kind: "diff-comment",
      label: `${file.path.split("/").pop()}:${lineNo}`,
      title: `${file.path}:${lineNo} — ${text}`,
      context: commentContext(file.path, lineNo, row.side, row.text, text),
      anchor: row.anchor,
    });
    setDraft("");
    setEditing(null);
    toast("Comment added to the composer", "success", 2000);
  };

  const lineRow = (row: Extract<Row, { kind: "line" }>) => {
    const file = props.diff.files[row.file]!;
    const key = `${diffId(props.diff)}:${row.file}:${row.side}`;
    const html = () => hl.line(key, languageOf(file.path), () => sides()[row.file]![row.side], row.index, row.text);
    const lineNo = (row.side === "old" ? row.oldNo : row.newNo) ?? 0;
    return (
      <div class={`diff-line diff-${row.line}`} classList={{ "has-comment": attached().has(row.anchor) }} data-anchor={row.anchor}>
        <span class="diff-no">{row.oldNo ?? ""}</span>
        <span class="diff-no">{row.newNo ?? ""}</span>
        <button
          type="button"
          class="diff-comment-btn"
          aria-label={`Comment on ${file.path} line ${lineNo}`}
          title="Comment on this line"
          onClick={() => {
            setDraft("");
            setEditing(editing() === row.anchor ? null : row.anchor);
          }}
        >
          <Icon name="plus" size={11} />
        </button>
        <span class="diff-sign">{row.line === "add" ? "+" : row.line === "remove" ? "−" : " "}</span>
        <code class="diff-code hljs" innerHTML={html()} />
      </div>
    );
  };

  const editorRow = (anchor: string) => {
    const line = () => rows().find((r): r is Extract<Row, { kind: "line" }> => r.kind === "line" && r.anchor === anchor);
    return (
      <form
        class="diff-editor"
        onSubmit={(e) => {
          e.preventDefault();
          const l = line();
          if (l) submit(l);
        }}
      >
        <textarea
          aria-label="Line comment"
          placeholder="Comment for the agent…"
          value={draft()}
          ref={(el) => queueMicrotask(() => el.focus())}
          onInput={(e) => setDraft(e.currentTarget.value)}
          onKeyDown={(e) => {
            if (e.key === "Escape") setEditing(null);
            if (e.key === "Enter" && (e.metaKey || e.ctrlKey)) {
              e.preventDefault();
              const l = line();
              if (l) submit(l);
            }
          }}
        />
        <div class="diff-editor-actions">
          <Button type="button" size="sm" variant="ghost" onClick={() => setEditing(null)}>
            Cancel
          </Button>
          <Button type="submit" size="sm" variant="primary" disabled={!draft().trim()}>
            Add to composer
          </Button>
        </div>
      </form>
    );
  };

  return (
    <div class="diff-scroll" ref={scroller} onScroll={(e) => setScrollTop(e.currentTarget.scrollTop)} data-rows={rows().length}>
      <div class="diff-canvas" style={{ height: `${offsets()[rows().length]}px` }}>
        <For each={visible()}>
          {(i) => {
            const row = () => rows()[i]!;
            // Line rows are keyed by their row object: the slot at index i shows another line
            // after a scroll, collapse or new diff.
            return (
              <div class="diff-row" data-drow={i} style={{ top: `${offsets()[i]}px`, height: `${ROW_HEIGHT[row().kind]}px` }}>
                <Switch>
                  <Match when={row().kind === "file" && (row() as Extract<Row, { kind: "file" }>)}>
                    {(f) => (
                      <button type="button" class="diff-file" aria-expanded={!f().collapsed} onClick={() => toggle(f().file)}>
                        <span class="diff-caret" aria-hidden="true">
                          <Icon name={f().collapsed ? "chevron-right" : "chevron-down"} size={11} />
                        </span>
                        <span class={`diff-status diff-status-${f().status}`}>{STATUS_LETTER[f().status]}</span>
                        <span class="diff-path" title={f().oldPath ? `${f().oldPath} → ${f().path}` : f().path}>
                          {f().oldPath ? `${f().oldPath} → ${f().path}` : f().path}
                        </span>
                        <span class="diff-stat">
                          <span class="diff-add-count">+{f().additions}</span> <span class="diff-del-count">−{f().deletions}</span>
                          <span class="diff-dots" aria-hidden="true">
                            <For each={statDots(f().additions, f().deletions)}>{(d) => <i class={`is-${d}`} />}</For>
                          </span>
                        </span>
                      </button>
                    )}
                  </Match>
                  <Match when={row().kind === "hunk" && (row() as Extract<Row, { kind: "hunk" }>)}>
                    {(h) => <div class="diff-hunk">{h().header}</div>}
                  </Match>
                  <Match when={row().kind === "line" && (row() as Extract<Row, { kind: "line" }>)} keyed>
                    {(l) => lineRow(l)}
                  </Match>
                  <Match when={row().kind === "editor" && (row() as Extract<Row, { kind: "editor" }>)} keyed>
                    {(e) => editorRow(e.anchor)}
                  </Match>
                  <Match when={row().kind === "note" && (row() as Extract<Row, { kind: "note" }>)}>
                    {(n) => <div class="diff-note muted">{n().text}</div>}
                  </Match>
                </Switch>
              </div>
            );
          }}
        </For>
      </div>
    </div>
  );
}

function DiffPanel(props: Partial<ThreadContext>) {
  const [mode, setMode] = createSignal<Mode>("uncommitted");
  const [run, setRun] = createSignal<string | null>(null);
  const [tick, setTick] = createSignal(0);
  const env = () => props.env;
  const status = () => (props.env && props.threadId ? props.env.thread(props.threadId).summary()?.status : undefined);
  // A turn that just ended changed the files, and its checkpoint lands a moment later: refresh on both.
  createEffect(on(status, (s, prev) => prev !== undefined && s !== prev && setTick((t) => t + 1), { defer: true }));
  const gitEpoch = () => (props.env && props.threadId ? props.env.thread(props.threadId).gitEpoch() : 0);
  createEffect(on(gitEpoch, () => setTick((t) => t + 1), { defer: true }));

  const [checkpoints] = createResource(
    () => (env()?.state() === "connected" && props.threadId && mode() === "turn" ? { env: env()!, thread: props.threadId, tick: tick() } : null),
    async ({ env, thread }) => {
      const ok = await env.call({ type: "git.checkpoints", thread_id: thread }, { quiet: true });
      return ok.type === "checkpoints" ? ok.checkpoints.filter((c) => c.ordinal > 0) : [];
    },
  );
  const turnRun = () => run() ?? checkpoints()?.at(-1)?.run_id ?? null;
  const target = (): DiffTarget | null => {
    switch (mode()) {
      case "uncommitted":
        return { type: "uncommitted" };
      case "branch":
        return { type: "branch" };
      case "turn": {
        const r = turnRun();
        return r ? { type: "turn", run_id: r } : null;
      }
    }
  };
  const [diff] = createResource(
    () => {
      const t = target();
      return env()?.state() === "connected" && props.threadId && t ? { env: env()!, thread: props.threadId, target: t, tick: tick() } : null;
    },
    async ({ env, thread, target }) => {
      const ok = await env.call({ type: "git.diff", thread_id: thread, target }, { quiet: true });
      if (ok.type !== "diff") throw new Error(`The machine sent an unexpected reply (${ok.type}); it may run a different tandem version`);
      return ok.diff;
    },
  );
  const [revertOpen, setRevertOpen] = createSignal(false);
  const [worktreeOpen, setWorktreeOpen] = createSignal(false);
  const summary = () => (props.env && props.threadId ? props.env.thread(props.threadId).summary() : undefined);
  const inProject = () => !!summary()?.project_id || !!summary()?.worktree;
  // A worktree can only be added before the first turn: nothing has run while head_seq is low
  // and the thread never left idle; the daemon has the final word.
  const canAddWorktree = () => !!summary()?.project_id && !summary()?.worktree;
  const totals = () => {
    const d = diff();
    if (!d) return null;
    return d.files.reduce((a, f) => ({ add: a.add + f.additions, del: a.del + f.deletions }), { add: 0, del: 0 });
  };

  return (
    <div class="diff-panel" data-thread={props.threadId}>
      <header class="diff-toolbar">
        <div class="segmented" role="tablist" aria-label="Diff target">
          <For each={["turn", "uncommitted", "branch"] as const}>
            {(m) => (
              <button type="button" role="tab" aria-selected={mode() === m} classList={{ active: mode() === m }} onClick={() => setMode(m)}>
                {m === "turn" ? "Turn" : m === "uncommitted" ? "Uncommitted" : "Branch"}
              </button>
            )}
          </For>
        </div>
        <Show when={mode() === "turn" && (checkpoints()?.length ?? 0) > 0}>
          <select aria-label="Turn" class="diff-turn" value={turnRun() ?? ""} onChange={(e) => setRun(e.currentTarget.value)}>
            <For each={checkpoints()}>{(c: CheckpointInfo) => <option value={c.run_id}>Turn {c.ordinal}{c.state === "too_large" ? " (too large)" : ""}</option>}</For>
          </select>
        </Show>
        <span class="diff-summary muted small">
          <Show when={totals()}>
            {(t) => (
              <>
                {diff()!.files.length} {diff()!.files.length === 1 ? "file" : "files"} <span class="diff-add-count">+{t().add}</span>{" "}
                <span class="diff-del-count">−{t().del}</span>
              </>
            )}
          </Show>
        </span>
        <Show when={summary()?.worktree}>
          {(wt) => (
            <span class="diff-worktree small muted" data-testid="thread-worktree" title={wt().path}>
              <Icon name="branch" size={13} /> {wt().branch}
            </span>
          )}
        </Show>
        <Show when={canAddWorktree()}>
          <Button size="sm" variant="ghost" onClick={() => setWorktreeOpen(true)} title="Give this thread its own worktree">
            Worktree…
          </Button>
        </Show>
        <Show when={inProject()}>
          <Button size="sm" variant="ghost" onClick={() => setRevertOpen(true)} title="Revert files and conversation to a checkpoint">
            Revert…
          </Button>
        </Show>
        <Button size="sm" variant="ghost" class="diff-refresh" aria-label="Refresh diff" title="Refresh" onClick={() => setTick((t) => t + 1)}>
          <Icon name="refresh" size={14} />
        </Button>
      </header>
      <Show when={props.env && props.threadId}>
        <RevertDialog
          env={props.env!}
          threadId={props.threadId!}
          open={revertOpen()}
          onClose={() => setRevertOpen(false)}
          onReverted={() => setTick((t) => t + 1)}
        />
      </Show>
      <Show when={props.env && summary()}>
        {(s) => <WorktreeDialog env={props.env!} thread={s()} open={worktreeOpen()} onClose={() => setWorktreeOpen(false)} />}
      </Show>
      <Show when={diff()?.truncated}>
        <p class="diff-banner">This diff hit a size limit; some files are missing.</p>
      </Show>
      <Switch>
        <Match when={!props.env || !props.threadId}>
          <p class="muted pad">No thread.</p>
        </Match>
        <Match when={mode() === "turn" && checkpoints.state === "ready" && checkpoints()!.length === 0}>
          <p class="muted pad">No turns have finished yet.</p>
        </Match>
        <Match when={diff.error as unknown}>{(e) => <p class="muted pad">{errorText(e())}</p>}</Match>
        <Match when={checkpoints.error as unknown}>{(e) => <p class="muted pad">{errorText(e())}</p>}</Match>
        <Match when={diff.loading && !diff.latest}>
          <p class="muted pad diff-loading">
            <span class="spinner" /> Loading…
          </p>
        </Match>
        <Match when={diff.latest && diff.latest.files.length === 0}>
          <EmptyState compact title="Clear skies">
            No changes.
          </EmptyState>
        </Match>
        <Match when={diff.latest}>{(d) => <DiffBody env={props.env!} threadId={props.threadId!} diff={d()} />}</Match>
      </Switch>
    </div>
  );
}

export function register(): void {
  registerPanel({ id: "diff", slot: "thread-aside", title: "Diff", order: 20, component: DiffPanel });
}
