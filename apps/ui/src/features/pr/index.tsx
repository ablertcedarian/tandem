import { type Accessor, createSignal, For, onCleanup, Show } from "solid-js";
import { registerPanel, type ThreadContext } from "../../shell/extensions";
import type { Environment } from "../../state/environment";
import type { AutofixEventKind, PullRequestEntry, PullRequestInfo } from "../../gen/proto";
import { Button, EmptyState, Icon, type IconName, Input, toast } from "../../ui";
import {
  ago,
  anyAutofix,
  autofixStatus,
  checksSummary,
  isPrRef,
  logOf,
  numberOf,
  POLL_MS,
  type PrView,
  repoOf,
  reviewLabel,
  sourceLabel,
  stateLabel,
  toneOf,
  viewOf,
} from "./model";
import "./pr.css";

/**
 * Pull requests (`pr.*`): a chip in the thread header and a PR panel listing the thread's PRs,
 * each with its own Mark ready and Auto-fix switches. The daemon runs `gh` in the thread's checkout; the chip and panel share one
 * poll per thread, which runs only while one of them is on screen.
 */

interface Entry {
  view: Accessor<PrView | null>;
  set: (v: PrView | null) => void;
  refresh: (force?: boolean) => Promise<void>;
  users: number;
  timer?: ReturnType<typeof setInterval>;
}

const entries = new Map<string, Entry>();

function message(e: unknown): string {
  return e instanceof Error ? e.message : String(e);
}

function usePr(env: Environment, threadId: string): Entry {
  const key = `${env.id}/${threadId}`;
  let entry = entries.get(key);
  if (!entry) {
    const [view, set] = createSignal<PrView | null>(null);
    const e: Entry = {
      view,
      set,
      users: 0,
      refresh: async (force = false) => {
        if (env.state() !== "connected") return;
        try {
          const v = viewOf(await env.call({ type: "pr.status", thread_id: threadId, refresh: force }, { quiet: true }));
          if (v) set(v);
        } catch {
          // An older daemon without `pr.*`, or a thread that went away: no chip.
        }
      },
    };
    entries.set(key, e);
    entry = e;
  }
  const e = entry;
  if (e.users++ === 0) {
    void e.refresh();
    e.timer = setInterval(() => void e.refresh(), POLL_MS);
  }
  onCleanup(() => {
    if (--e.users === 0) {
      clearInterval(e.timer);
      e.timer = undefined;
    }
  });
  return e;
}

function PrChip(props: Partial<ThreadContext>) {
  if (!props.env || !props.threadId) return null;
  const pr = usePr(props.env, props.threadId);
  const more = () => Math.max(0, (pr.view()?.prs.length ?? 0) - 1);
  return (
    <Show when={pr.view()?.pr}>
      {(p) => (
        <a
          class={`pr-chip tone-${toneOf(p())}`}
          href={p().url}
          target="_blank"
          rel="noreferrer"
          title={`${p().title}\n${checksSummary(p())}${more() ? `\n${more()} more in the PR panel` : ""}${anyAutofix(pr.view()) ? "\nAuto-fix is on" : ""}`}
          data-testid="pr-chip"
        >
          <Icon name="branch" size={12} />
          <span class="pr-chip-number">#{p().number}</span>
          <span class="pr-chip-state">{stateLabel(p())}</span>
          <span class="pr-chip-dot" aria-hidden="true" />
          <Show when={more()}>{(n) => <span class="pr-chip-more">+{n()}</span>}</Show>
          <Show when={anyAutofix(pr.view())}>
            <span class="pr-chip-autofix" aria-label="Auto-fix on">
              <Icon name="refresh" size={11} />
            </span>
          </Show>
        </a>
      )}
    </Show>
  );
}

/** A labelled switch. Not named `Switch`: Solid's compiler swaps a `<Switch>` tag for its own built-in. */
function PrToggle(props: { label: string; hint: string; checked: boolean; disabled?: boolean; onChange: (v: boolean) => void; testid: string }) {
  return (
    <label class="pr-switch" classList={{ disabled: !!props.disabled }}>
      <span class="pr-switch-text">
        <span class="pr-switch-label">{props.label}</span>
        <span class="muted small">{props.hint}</span>
      </span>
      <input
        type="checkbox"
        role="switch"
        checked={props.checked}
        disabled={props.disabled}
        data-testid={props.testid}
        onChange={(e) => props.onChange(e.currentTarget.checked)}
      />
      <span class="pr-switch-track" aria-hidden="true" />
    </label>
  );
}

function AddForm(props: { busy: boolean; label: string; onAdd: (ref: string) => Promise<boolean> }) {
  const [ref, setRef] = createSignal("");
  return (
    <form
      class="pr-bind"
      onSubmit={(e) => {
        e.preventDefault();
        if (isPrRef(ref())) void props.onAdd(ref().trim()).then((ok) => ok && setRef(""));
      }}
    >
      <Input
        placeholder="PR number or URL"
        aria-label="Pull request number or URL"
        value={ref()}
        onInput={(e) => setRef(e.currentTarget.value)}
        data-testid="pr-bind-input"
      />
      <Button size="sm" type="submit" disabled={props.busy || !isPrRef(ref())} data-testid="pr-bind">
        {props.label}
      </Button>
    </form>
  );
}

const EVENT_ICON: Record<AutofixEventKind, IconName> = { started: "check", fix: "tool", stopped: "stop", error: "warning" };

const AUTOFIX_HINT =
  "When CI fails, a merge conflict appears or someone else comments, wake this thread to fix, commit and push. Waits for a running turn; stops when the PR merges or closes. Never merges.";
const AUTOFIX_HINT_SHORT = "Fix failing CI, conflicts and new comments here. Never merges.";

interface CardProps {
  entry: PullRequestEntry;
  many: boolean;
  busy: boolean;
  onReady: (url: string, ready: boolean) => void;
  onAutofix: (url: string, enabled: boolean) => void;
  onRemove: (e: PullRequestEntry) => void;
}

function RemoveButton(props: { entry: PullRequestEntry; busy: boolean; onRemove: (e: PullRequestEntry) => void }) {
  return (
    <Button
      size="sm"
      variant="ghost"
      class="pr-remove"
      aria-label="Remove from this thread"
      title={props.entry.source === "added" ? "Remove from this thread" : "Hide from this thread"}
      disabled={props.busy}
      data-testid="pr-remove"
      onClick={() => props.onRemove(props.entry)}
    >
      <Icon name="close" size={12} />
    </Button>
  );
}

/** One PR: title, where it lives, checks, the two switches and its auto-fix activity. */
function PrCard(props: CardProps) {
  const autofix = () => props.entry.autofix;
  return (
    <article class="pr-card" data-testid="pr-card">
      <Show
        when={props.entry.info}
        fallback={
          <>
            <div class="pr-card-head">
              <a class="pr-title" href={props.entry.url} target="_blank" rel="noreferrer">
                <span class="pr-title-number">#{numberOf(props.entry.url) ?? "?"}</span> {repoOf(props.entry.url)}
              </a>
              <RemoveButton entry={props.entry} busy={props.busy} onRemove={props.onRemove} />
            </div>
            <p class="muted small pr-meta">{props.entry.note ?? "Could not read this pull request."}</p>
          </>
        }
      >
        {(p: () => PullRequestInfo) => (
          <>
            <div class="pr-card-head">
              <a class={`pr-title tone-${toneOf(p())}`} href={p().url} target="_blank" rel="noreferrer">
                <span class="pr-title-number">#{p().number}</span> {p().title}
              </a>
              <RemoveButton entry={props.entry} busy={props.busy} onRemove={props.onRemove} />
            </div>
            <p class="muted small pr-meta">
              {repoOf(p().url)} · {stateLabel(p())} · <code>{p().head_branch}</code>
              <Show when={reviewLabel(p())}>{(r) => <> · {r()}</>}</Show>
              <Show when={p().mergeable === "conflicting"}>
                {" "}
                · <span class="pr-conflict">merge conflict</span>
              </Show>
              <Show when={props.many}> · {sourceLabel(props.entry.source)}</Show>
            </p>
            <section class="pr-checks" aria-label="Checks">
              <p class="pr-checks-summary">
                <span class={`pr-chip-dot tone-${toneOf(p())}`} aria-hidden="true" /> {checksSummary(p())}
              </p>
              <Show when={p().checks.failing.length > 0}>
                <ul class="plain-list small pr-failing">
                  <For each={p().checks.failing}>
                    {(name) => (
                      <li>
                        <Icon name="warning" size={11} /> {name}
                      </li>
                    )}
                  </For>
                </ul>
              </Show>
            </section>
            <div class="pr-switches">
              <PrToggle
                label="Ready for review"
                hint={p().is_draft ? "Draft: reviewers are not notified yet." : "Reviewers can see it. Turn off to go back to draft."}
                checked={!p().is_draft}
                disabled={props.busy || p().state !== "open"}
                testid="pr-mark-ready"
                onChange={(ready) => props.onReady(props.entry.url, ready)}
              />
              <PrToggle
                label="Auto-fix"
                hint={props.many ? AUTOFIX_HINT_SHORT : AUTOFIX_HINT}
                checked={autofix().enabled}
                disabled={props.busy || (p().state !== "open" && !autofix().enabled)}
                testid="pr-autofix"
                onChange={(enabled) => props.onAutofix(props.entry.url, enabled)}
              />
            </div>
            <section class="pr-autofix" aria-label="Auto-fix activity" data-testid="pr-autofix-status">
              <p class="small pr-autofix-status" classList={{ muted: !autofix().enabled }}>
                <Show when={autofix().enabled}>
                  <span class="pr-chip-dot tone-ok pr-autofix-live" aria-hidden="true" />{" "}
                </Show>
                {autofixStatus(autofix(), p())}
                <Show when={autofix().enabled && autofix().last_poll_ms}>{(t) => <span class="muted"> · checked {ago(t())}</span>}</Show>
              </p>
              <Show when={logOf(autofix()).length > 0}>
                <ol class="plain-list small pr-autofix-log">
                  <For each={logOf(autofix(), props.many ? 3 : 8)}>
                    {(e) => (
                      <li class={`pr-log-${e.kind}`}>
                        <Icon name={EVENT_ICON[e.kind]} size={11} />
                        <span class="pr-log-text">{e.text}</span>
                        <time class="muted" datetime={new Date(e.at_ms).toISOString()} title={new Date(e.at_ms).toLocaleString()}>
                          {ago(e.at_ms)}
                        </time>
                      </li>
                    )}
                  </For>
                </ol>
              </Show>
            </section>
          </>
        )}
      </Show>
    </article>
  );
}

function PrPanel(props: Partial<ThreadContext>) {
  if (!props.env || !props.threadId) return null;
  const env = props.env;
  const threadId = props.threadId;
  const pr = usePr(env, threadId);
  const [busy, setBusy] = createSignal(false);
  const act = async (rpc: Parameters<Environment["call"]>[0], done: string): Promise<boolean> => {
    setBusy(true);
    try {
      const v = viewOf(await env.call(rpc));
      if (v) pr.set(v);
      toast(done, "success", 2500);
      return true;
    } catch (e) {
      toast(message(e), "error");
      return false;
    } finally {
      setBusy(false);
    }
  };
  const prs = () => pr.view()?.prs ?? [];
  const add = (ref: string) => act({ type: "pr.add", thread_id: threadId, pr: ref }, "Added the pull request");
  const remove = (e: PullRequestEntry) => {
    const n = e.info?.number ?? numberOf(e.url);
    void act({ type: "pr.remove", thread_id: threadId, url: e.url }, n ? `Removed #${n}` : "Removed");
  };
  return (
    <div class="panel pr-panel">
      <header class="pr-panel-head">
        <h2 class="card-title">{prs().length > 1 ? "Pull requests" : "Pull request"}</h2>
        <Button size="sm" variant="ghost" aria-label="Refresh" title="Refresh" onClick={() => void pr.refresh(true)}>
          <Icon name="refresh" size={13} />
        </Button>
      </header>
      <Show
        when={prs().length > 0}
        fallback={
          <>
            <EmptyState title={pr.view() ? "No pull request" : "Looking for a pull request…"} compact>
              {pr.view()?.note ?? "Checking this branch with gh."}
            </EmptyState>
            <Show when={pr.view()}>
              <p class="muted small pr-bind-hint">Or watch a pull request that is not on this thread's branch:</p>
              <AddForm busy={busy()} label="Watch" onAdd={add} />
            </Show>
          </>
        }
      >
        <div class="pr-cards">
          <For each={prs()}>
            {(e) => (
              <PrCard
                entry={e}
                many={prs().length > 1}
                busy={busy()}
                onRemove={remove}
                onReady={(url, ready) =>
                  void act({ type: "pr.mark_ready", thread_id: threadId, ready, pr: url }, ready ? "Marked ready for review" : "Back to draft")
                }
                onAutofix={(url, enabled) =>
                  void act({ type: "pr.set_autofix", thread_id: threadId, enabled, pr: url }, enabled ? "Auto-fix is on" : "Auto-fix is off")
                }
              />
            )}
          </For>
        </div>
        <details class="pr-bind-more">
          <summary class="muted small">Add a pull request</summary>
          <AddForm busy={busy()} label="Add" onAdd={add} />
        </details>
      </Show>
    </div>
  );
}

export function register(): void {
  registerPanel({ id: "pr-chip", slot: "thread-header", title: "Pull request", component: PrChip });
  registerPanel({ id: "pr", slot: "thread-aside", title: "PR", order: 25, component: PrPanel });
}
