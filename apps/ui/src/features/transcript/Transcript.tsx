import { A, useNavigate } from "@solidjs/router";
import { createContext, createMemo, createSignal, For, Match, onCleanup, onMount, Show, Switch, useContext } from "solid-js";
import { copyText } from "../../lib/copy";
import type { ItemKind } from "../../gen/proto";
import { seedComposer } from "../../shell/composer-chips";
import { threadPath } from "../../shell/context";
import { openThreadFile, type ThreadContext } from "../../shell/extensions";
import { fromFileHref } from "../../lib/file-links";
import type { Environment } from "../../state/environment";
import { displayName, isMe } from "../../state/roles";
import type { ItemModel, ThreadModel } from "../../state/thread";
import { Button, EmptyState, Icon, type IconName, type MenuItem, openContextMenu, toast, wantsNativeContextMenu } from "../../ui";
import { ArtifactCards } from "../artifacts";
import { threadArtifacts } from "../artifacts/thread";
import { delegateBadge, delegatedTask, liveChildStatus } from "./delegate";
import { Markdown } from "./Markdown";
import { RewindDialog, RewindPicker } from "./RewindDialog";
import { rewindOffer } from "./rewind";
import { type ActivityMode, foldRows, type Row, type RowInput, sameRow, summarizeKinds, tailLines, toolQuestions, toolTitle } from "./rows";

const MODE_KEY = "tandem.activityMode";

/** Per-device activity-log mode; storage may be unavailable (private windows), so it is best effort. */
function loadActivityMode(): ActivityMode {
  try {
    return globalThis.localStorage?.getItem(MODE_KEY) === "hide_successful" ? "hide_successful" : "all";
  } catch {
    return "all";
  }
}

function saveActivityMode(m: ActivityMode): void {
  try {
    globalThis.localStorage?.setItem(MODE_KEY, m);
  } catch {
    /* per-device convenience only */
  }
}
import { VirtualList, type VirtualListApi } from "./VirtualList";

const BASE_HEIGHT: Partial<Record<ItemKind, number>> = {
  user_message: 56,
  assistant_message: 48,
  reasoning: 36,
  tool_call: 40,
  command: 40,
  file_change: 40,
  mcp_tool_call: 40,
  notice: 32,
};

/** Height guess per kind plus a length bucket, so the scrollbar barely moves once rows measure. */
export function estimateItemHeight(item: ItemModel | undefined, width = 720): number {
  if (!item) return 48;
  const base = BASE_HEIGHT[item.kind] ?? 44;
  if (item.kind !== "assistant_message" && item.kind !== "user_message") return base;
  const charsPerLine = Math.max(40, Math.floor(width / 8));
  const lines = Math.ceil(item.value.length / charsPerLine) + (item.value.match(/\n/g)?.length ?? 0) / 2;
  return base + Math.min(lines, 400) * 20;
}

const LABEL: Partial<Record<ItemKind, string>> = {
  user_message: "You",
  assistant_message: "Agent",
  reasoning: "Thinking",
  plan: "Plan",
  tool_call: "Tool",
  command: "Command",
  file_change: "Edit",
  mcp_tool_call: "MCP",
  web_search: "Search",
  subagent: "Subagent",
  comment: "Comment",
  notice: "Notice",
  error: "Error",
};

const ICON: Partial<Record<ItemKind, IconName>> = {
  reasoning: "thought",
  tool_call: "tool",
  command: "prompt",
  file_change: "pencil",
  mcp_tool_call: "exchange",
  web_search: "search",
  subagent: "subagent",
};

/** Lines of output a finished tool item shows before "Show all". Running items show their tail. */
const OUTPUT_PREVIEW_LINES = 8;

interface TranscriptCtx {
  env: Environment | null;
  thread: ThreadModel;
  /** "Fork from here" on a message; absent where forking is not offered. */
  onFork?: (itemId: string) => void;
  /** "Rewind to here" on a prompt; absent where reverting is not offered. */
  onRewind?: (itemId: string) => void;
}

const Ctx = createContext<TranscriptCtx>();

function StatusBadge(props: { item: ItemModel }) {
  return (
    <Show when={props.item.status() !== "completed"}>
      <span class={`item-status status-${props.item.status()}`}>{props.item.status() === "in_progress" ? "running" : props.item.status()}</span>
    </Show>
  );
}

function ToolItem(props: { item: ItemModel; compact?: boolean }) {
  const ctx = useContext(Ctx)!;
  const item = props.item;
  const [showAll, setShowAll] = createSignal(false);
  // Output the snapshot left out loads once the row is drawn (rows are virtualized).
  onMount(() => !props.compact && ctx.env?.loadText(ctx.thread.id, item.id));
  const running = () => item.status() === "in_progress";
  const title = () => toolTitle(item.meta());
  const questions = createMemo(() => toolQuestions(item.meta()));
  const output = createMemo(() => {
    const text = item.text();
    if (showAll()) return { text, hidden: 0 };
    return tailLines(text, running() ? OUTPUT_PREVIEW_LINES : OUTPUT_PREVIEW_LINES);
  });
  const stopTask = async () => {
    if (!ctx.env) return;
    try {
      await ctx.env.call({ type: "task.stop", thread_id: ctx.thread.id, item_id: item.id });
    } catch (e) {
      toast(`Could not stop the task: ${(e as Error).message}`, "warning");
    }
  };
  return (
    <div class="tool">
      <header class="item-header">
        <span class="tool-icon" aria-hidden="true">
          <Icon name={ICON[item.kind] ?? "dot"} size={13} />
        </span>
        <span class="item-label">{item.meta().tool_name ?? LABEL[item.kind] ?? item.kind}</span>
        <Show when={title()}>
          <code class="item-title" title={title()}>
            {title()}
          </code>
        </Show>
        <StatusBadge item={item} />
        <Show when={item.meta().exit_code != null}>
          <span class="badge" classList={{ "status-failed": item.meta().exit_code !== 0 }}>
            exit {item.meta().exit_code}
          </span>
        </Show>
        <Show when={running() && item.meta().task_id && ctx.env}>
          <Button size="sm" variant="ghost" onClick={stopTask} title="Stop this background task">
            Stop task
          </Button>
        </Show>
      </header>
      <Show when={questions().length > 0}>
        <div class="tool-questions" data-testid="tool-questions">
          <For each={questions()}>
            {(q) => (
              <div class="tool-question">
                <p>{q.question}</p>
                <Show when={q.options.length > 0}>
                  <ol>
                    <For each={q.options}>{(o) => <li>{o}</li>}</For>
                  </ol>
                </Show>
              </div>
            )}
          </For>
          <p class="muted">Reply in a message to answer.</p>
        </div>
      </Show>
      <Show when={item.kind === "file_change" && (item.meta().paths?.length ?? 0) > 0}>
        <ul class="paths">
          <For each={item.meta().paths}>
            {(p) => (
              <li>
                <Show when={ctx.env} fallback={p}>
                  {(env) => (
                    <button type="button" class="link-button file-link" title={`Open ${p}`} onClick={() => openThreadFile(env().id, ctx.thread.id, p)}>
                      {p}
                    </button>
                  )}
                </Show>
              </li>
            )}
          </For>
        </ul>
      </Show>
      <Show when={item.kind === "file_change"}>
        <ArtifactCards env={ctx.env} thread={ctx.thread} itemId={item.id} />
      </Show>
      <Show when={!props.compact && item.text()}>
        <pre class="item-output">{output().text}</pre>
        <Show when={output().hidden > 0 || showAll()}>
          <button type="button" class="link-button" onClick={() => setShowAll((v) => !v)}>
            {showAll() ? "Show less" : `Show all (${output().hidden} more lines)`}
          </button>
        </Show>
      </Show>
    </div>
  );
}

function ReasoningItem(props: { item: ItemModel }) {
  const [open, setOpen] = createSignal(false);
  return (
    <div class="reasoning">
      <button type="button" class="link-button item-label" aria-expanded={open()} onClick={() => setOpen((o) => !o)}>
        <Icon name={open() ? "chevron-down" : "chevron-right"} size={11} /> {props.item.status() === "in_progress" ? "Thinking…" : "Thought"}
      </button>
      <Show when={open()}>
        <div class="reasoning-text">{props.item.text()}</div>
      </Show>
    </div>
  );
}

/**
 * A native subagent: its own items nested and read-only (R6 §3.12). A `delegate_task` subagent
 * (another harness, run by tandem as a child thread) shows its harness/model, the child's live
 * status and a link to the child thread instead.
 */
function SubagentItem(props: { item: ItemModel; children: string[] }) {
  const ctx = useContext(Ctx)!;
  const [open, setOpen] = createSignal(false);
  const kids = () => props.children.map((id) => ctx.thread.item(id)).filter((x): x is ItemModel => !!x);
  const delegated = createMemo(() => delegatedTask(props.item.meta()));
  const child = () => {
    const d = delegated();
    return d ? ctx.env?.threadList().find((t) => t.thread_id === d.childThreadId) : undefined;
  };
  const live = () => liveChildStatus(child(), props.item.status() === "in_progress");
  return (
    <div class="subagent" classList={{ "subagent-delegated": !!delegated() }}>
      <header class="item-header">
        <span class="tool-icon" aria-hidden="true">
          <Icon name="subagent" size={13} />
        </span>
        <span class="item-label">{delegated() ? "Delegated" : "Subagent"}</span>
        <span class="item-title">{props.item.meta().title ?? props.item.meta().tool_name ?? ""}</span>
        <Show when={delegated()} fallback={<StatusBadge item={props.item} />}>
          {(d) => (
            <>
              <span class="badge" data-testid="delegate-harness">
                {delegateBadge(d())}
              </span>
              <Show when={live()} fallback={<StatusBadge item={props.item} />}>
                {(l) => <span class={`item-status status-${l().status}`}>{l().label}</span>}
              </Show>
              <Show when={d().workspace === "worktree"}>
                <span class="badge muted">own worktree</span>
              </Show>
              <Show when={ctx.env}>
                {(env) => (
                  <A href={threadPath(env().id, d().childThreadId)} class="link-button small" data-testid="delegate-open">
                    Open thread →
                  </A>
                )}
              </Show>
            </>
          )}
        </Show>
        <Show when={!delegated()}>
          <span class="badge muted">read-only</span>
        </Show>
      </header>
      <Show when={props.item.text()}>
        <div class="subagent-text">
          <Markdown id={props.item.id} text={props.item.text()} final={props.item.status() !== "in_progress"} />
        </div>
      </Show>
      <Show when={kids().length > 0}>
        <button type="button" class="link-button" aria-expanded={open()} onClick={() => setOpen((o) => !o)}>
          <Icon name={open() ? "chevron-down" : "chevron-right"} size={11} /> {open() ? "Hide" : "Show"} {kids().length} {kids().length === 1 ? "step" : "steps"}
        </button>
        <Show when={open()}>
          <div class="subagent-children">
            <For each={kids()}>{(k) => <ItemView item={k} children={[]} nested />}</For>
          </div>
        </Show>
      </Show>
    </div>
  );
}

/**
 * Who wrote a message (SPEC §10.4 attribution): "You" for this connection's own principal,
 * otherwise the author's name on one line with bidi and control characters removed, and a
 * badge for guests and agents.
 */
function AuthorLabel(props: { item: ItemModel }) {
  const ctx = useContext(Ctx);
  const author = () => props.item.author;
  const mine = () => isMe(ctx?.env?.welcome() ?? null, author());
  return (
    <span class="item-label" data-author-kind={author()?.kind ?? undefined}>
      <Show when={author() && !mine()} fallback={LABEL[props.item.kind] ?? props.item.kind}>
        <bdi class="author-name">{displayName(author()!.name, author()!.kind === "agent" ? "Agent" : "Someone")}</bdi>
        <Show when={author()!.kind === "guest" || author()!.kind === "agent"}>
          <span class="author-kind badge">{author()!.kind}</span>
        </Show>
      </Show>
    </span>
  );
}

/**
 * "Fork from here" (SPEC M6): a new thread seeded with the conversation up to this message. At
 * a prompt the fork stops before it (and offers it back in the composer); at a reply it keeps
 * the whole turn.
 */
function ForkButton(props: { item: ItemModel }) {
  const ctx = useContext(Ctx);
  const ready = () => !!ctx?.onFork && props.item.status() !== "in_progress" && !props.item.provisional();
  return (
    <Show when={ready()}>
      <button
        type="button"
        class="item-action link-button small"
        title={props.item.kind === "user_message" ? "New thread with the conversation before this message" : "New thread with the conversation up to here"}
        data-testid="fork-here"
        onClick={() => ctx!.onFork!(props.item.id)}
      >
        <Icon name="branch" size={11} /> Fork from here
      </button>
    </Show>
  );
}

/**
 * "Rewind to here" (`thread.rewind`): roll the thread back to just before this prompt and get
 * its text back in the composer. The panel confirms first.
 */
function RewindButton(props: { item: ItemModel }) {
  const ctx = useContext(Ctx);
  const offer = () => (ctx?.onRewind ? rewindOffer(ctx.thread, props.item) : null);
  const disabled = () => {
    const o = offer();
    return o?.offered ? o.disabled : null;
  };
  return (
    <Show when={offer()?.offered}>
      {/* The reason sits on a wrapper: a disabled button shows no tooltip in some browsers. */}
      <span class="item-action" title={disabled() ?? "Remove this message and everything after it, and edit it again"}>
        <button type="button" class="link-button small" disabled={!!disabled()} data-testid="rewind-here" onClick={() => ctx!.onRewind!(props.item.id)}>
          <Icon name="undo" size={11} /> Rewind to here
        </button>
      </span>
    </Show>
  );
}

/** Right-click on a message: the same actions as its hover buttons, plus Copy. */
const MENU_KINDS = new Set(["assistant_message", "user_message", "plan", "comment"]);
function itemMenu(item: ItemModel, ctx: TranscriptCtx | undefined, nested: boolean): MenuItem[] {
  const onFork = ctx?.onFork;
  const out: MenuItem[] = [];
  if (!MENU_KINDS.has(item.kind)) return out;
  out.push({
    label: "Copy message",
    disabled: !item.text(),
    onSelect: () => void copyText(item.text()),
  });
  const forkable = item.kind === "user_message" || (item.kind === "assistant_message" && !nested);
  if (onFork && forkable) {
    out.push({ label: "Fork from here", disabled: item.status() === "in_progress" || item.provisional(), onSelect: () => onFork(item.id) });
  }
  const onRewind = ctx?.onRewind;
  const rewind = onRewind ? rewindOffer(ctx.thread, item) : null;
  if (onRewind && rewind?.offered) {
    out.push({ label: "Rewind to here", disabled: !!rewind.disabled, onSelect: () => onRewind(item.id) });
  }
  return out;
}

function ItemView(props: { item: ItemModel; children: string[]; nested?: boolean }) {
  const item = props.item;
  const ctx = useContext(Ctx);
  const label = () => (item.author?.name ? displayName(item.author.name) : (LABEL[item.kind] ?? item.kind));
  const onContextMenu = (e: MouseEvent) => {
    if (wantsNativeContextMenu(e.target)) return;
    openContextMenu(e, itemMenu(item, ctx, !!props.nested));
  };
  return (
    <article
      class={`item item-${item.kind}`}
      classList={{ "is-streaming": item.status() === "in_progress", "is-provisional": item.provisional(), "is-nested": !!props.nested }}
      data-item={item.id}
      data-kind={item.kind}
      onContextMenu={onContextMenu}
    >
      <Switch
        fallback={
          <>
            <header class="item-header">
              <span class="item-label">{label()}</span>
              <StatusBadge item={item} />
            </header>
            <pre class="item-output">{item.text()}</pre>
          </>
        }
      >
        <Match when={item.kind === "assistant_message" || item.kind === "plan" || item.kind === "comment"}>
          <header class="item-header">
            <Show when={item.kind === "comment"} fallback={<span class="item-label">{label()}</span>}>
              <AuthorLabel item={item} />
            </Show>
            <Show when={item.meta().title}>{(t) => <span class="item-title">{t()}</span>}</Show>
            <StatusBadge item={item} />
            <Show when={item.kind === "assistant_message" && !props.nested}>
              <ForkButton item={item} />
            </Show>
          </header>
          <Markdown id={item.id} text={item.text()} final={item.status() !== "in_progress"} />
          <Show when={item.kind === "assistant_message" && ctx}>{(c) => <ArtifactCards env={c().env} thread={c().thread} itemId={item.id} />}</Show>
        </Match>
        <Match when={item.kind === "user_message"}>
          <header class="item-header">
            <AuthorLabel item={item} />
            <ForkButton item={item} />
            <RewindButton item={item} />
          </header>
          <div class="item-text">{item.text()}</div>
        </Match>
        <Match when={item.kind === "reasoning"}>
          <ReasoningItem item={item} />
        </Match>
        <Match when={item.kind === "subagent"}>
          <SubagentItem item={item} children={props.children} />
        </Match>
        <Match when={["tool_call", "command", "file_change", "mcp_tool_call", "web_search"].includes(item.kind)}>
          <ToolItem item={item} />
        </Match>
        <Match when={item.kind === "notice" || item.kind === "error"}>
          <div class={`notice notice-${item.kind}`} role={item.kind === "error" ? "alert" : undefined}>
            {item.text()}
          </div>
        </Match>
      </Switch>
    </article>
  );
}

function GroupRow(props: { row: Extract<Row, { type: "group" }>; onToggle: () => void }) {
  const ctx = useContext(Ctx)!;
  const items = () => props.row.items.map((id) => ctx.thread.item(id)).filter((x): x is ItemModel => !!x);
  const failed = () => items().filter((i) => i.status() === "failed" || i.status() === "declined").length;
  const running = () => items().some((i) => i.status() === "in_progress");
  const last = () => {
    const l = items()[items().length - 1];
    return l ? toolTitle(l.meta()) || LABEL[l.kind] || "" : "";
  };
  return (
    <button type="button" class="group-header" aria-expanded={props.row.expanded} onClick={() => props.onToggle()} data-group={props.row.id}>
      <Icon name={props.row.expanded ? "chevron-down" : "chevron-right"} size={11} />
      <span class="group-count">{items().length} steps</span>
      <span class="muted">{summarizeKinds(items().map((i) => i.kind))}</span>
      <Show when={!props.row.expanded && last()}>
        <code class="group-last">{last()}</code>
      </Show>
      <Show when={failed() > 0}>
        <span class="badge status-failed">{failed()} failed</span>
      </Show>
      <Show when={running()}>
        <span class="spinner" aria-label="running" />
      </Show>
    </button>
  );
}

export function TranscriptList(props: {
  thread: ThreadModel;
  env?: Environment | null;
  onFork?: (itemId: string) => void;
  onRewind?: (itemId: string) => void;
}) {
  const t = props.thread;
  const [expanded, setExpanded] = createSignal<ReadonlyMap<string, boolean>>(new Map());
  const [atBottom, setAtBottom] = createSignal(true);
  const [mode, setMode] = createSignal<ActivityMode>(loadActivityMode());
  const flipMode = () => {
    const next: ActivityMode = mode() === "all" ? "hide_successful" : "all";
    saveActivityMode(next);
    setMode(next);
  };
  let api: VirtualListApi | undefined;
  // Markdown file links (`#tandem-file=…`, see lib/file-links) open in the Files panel.
  const onFileLink = (e: MouseEvent) => {
    const a = (e.target as Element | null)?.closest?.("a[href]");
    const path = fromFileHref(a?.getAttribute("href"));
    if (!path) return;
    e.preventDefault();
    if (props.env) openThreadFile(props.env.id, t.id, path);
  };

  // Until the daemon (or the copy on this device) has said what is in the thread, an empty
  // list means "not loaded", never "no messages".
  const loading = () => t.subscription() === "subscribing" || (!!props.env && !t.hasCursor && props.env.state() !== "connected");
  const artifacts = threadArtifacts(t);
  const folded = createMemo(() => {
    const inputs: RowInput[] = [];
    const made = artifacts().byItem;
    for (const id of t.order()) {
      const item = t.item(id);
      if (!item) continue;
      inputs.push({ id, kind: item.kind, status: item.status(), runId: item.runId, parentId: item.meta().parent_item_id ?? null, pinned: made.has(id) || toolQuestions(item.meta()).length > 0 });
    }
    return foldRows(inputs, t.activeRun(), expanded(), mode());
  });
  const rowMap = createMemo(() => new Map(folded().rows.map((r) => [r.key, r])));
  const keys = createMemo<string[]>((prev) => {
    const next = folded().rows.map((r) => r.key);
    return prev && prev.length === next.length && prev.every((k, i) => k === next[i]) ? prev : next;
  });
  const toggle = (row: Extract<Row, { type: "group" }>) =>
    setExpanded((m) => new Map(m).set(row.id, !row.expanded));
  const estimate = (key: string) => {
    const row = rowMap().get(key);
    if (!row) return 48;
    if (row.type === "group") return 36;
    return estimateItemHeight(t.item(row.id));
  };

  return (
    <Ctx.Provider value={{ env: props.env ?? null, thread: t, onFork: props.onFork, onRewind: props.onRewind }}>
      <Show
        when={t.order().length > 0}
        fallback={
          <div class="transcript-empty">
            <Show when={!loading()} fallback="Loading…">
              <EmptyState title="Ready when you are">No messages yet. Say what you want done.</EmptyState>
            </Show>
          </div>
        }
      >
        <div class="transcript-wrap" onClick={onFileLink}>
          <div class="transcript-tools">
            <button type="button" class="link-button small" aria-pressed={mode() === "hide_successful"} onClick={flipMode} data-testid="activity-mode">
              {mode() === "all" ? "Hide successful steps" : "Show all steps"}
            </button>
          </div>
          <VirtualList
            ids={keys}
            estimate={estimate}
            class="transcript"
            follow
            onAtBottom={setAtBottom}
            onReachTop={() => void props.env?.loadOlder(t.id)}
            ref={(a) => (api = a)}
          >
            {(key) => {
              const row = createMemo(() => rowMap().get(key), undefined, { equals: sameRow });
              return (
                <Show when={row()} keyed>
                  {(r) =>
                    r.type === "group" ? (
                      <GroupRow row={r} onToggle={() => toggle(r)} />
                    ) : (
                      <Show when={t.item(r.id)}>{(i) => <ItemView item={i()} children={folded().children.get(r.id) ?? []} nested={r.nested} />}</Show>
                    )
                  }
                </Show>
              );
            }}
          </VirtualList>
          <Show when={!atBottom()}>
            <button type="button" class="jump-latest btn btn-secondary btn-sm" onClick={() => api?.scrollToBottom()}>
              Jump to latest <Icon name="arrow-down" size={12} />
            </button>
          </Show>
        </div>
      </Show>
    </Ctx.Provider>
  );
}

/** The thread-main panel: subscribes while mounted and marks the thread visited. */
export function TranscriptPanel(props: Partial<ThreadContext>) {
  const thread = createMemo(() => {
    if (!props.env || !props.threadId) return null;
    const env = props.env;
    const id = props.threadId;
    const t = env.hold(id);
    void env.call({ type: "thread.select", thread_id: id }, { quiet: true }).catch(() => {});
    // Stays subscribed for a while after switching away (Environment.KEEP_RECENT).
    onCleanup(() => env.release(id));
    return t;
  });
  const navigate = useNavigate();
  const fork = async (itemId: string) => {
    const env = props.env;
    if (!env || !props.threadId) return;
    try {
      const ok = await env.call({ type: "thread.fork", thread_id: props.threadId, item_id: itemId });
      if (ok.type !== "forked") return;
      if (ok.prompt) seedComposer(env.id, ok.thread.thread_id, ok.prompt);
      navigate(threadPath(env.id, ok.thread.thread_id));
    } catch (e) {
      toast(`Could not fork the thread: ${(e as Error).message}`, "warning");
    }
  };
  const [rewinding, setRewinding] = createSignal<string | null>(null);
  return (
    <Show when={thread()} keyed>
      {(t) => (
        <>
          <TranscriptList thread={t} env={props.env} onFork={(id) => void fork(id)} onRewind={setRewinding} />
          <Show when={props.env}>
            {(env) => (
              <>
                <RewindPicker env={env()} thread={t} onPick={setRewinding} />
                <RewindDialog env={env()} thread={t} itemId={rewinding()} onClose={() => setRewinding(null)} />
              </>
            )}
          </Show>
        </>
      )}
    </Show>
  );
}
