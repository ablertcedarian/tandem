import { createEffect, createMemo, createResource, createSignal, For, Match, onCleanup, Show, Switch } from "solid-js";
import type { FileContent } from "../../gen/proto";
import { fromFileHref, resolveRelative, viewOf } from "../../lib/file-links";
import { createIsolatedFrame } from "../../lib/isolation/frame";
import { registerPanel, setThreadFile, type ThreadContext, threadFile } from "../../shell/extensions";
import { RpcFailure } from "../../state/environment";
import { Button } from "../../ui";
import { Markdown } from "../transcript/Markdown";
import "./files.css";

/**
 * Files pane: one file of the thread's worktree or project checkout, read with `file.read`
 * (confined to that directory by the daemon). Markdown renders like transcript text, with a
 * raw/rendered toggle; HTML and SVG render only inside a static isolated frame (no scripts,
 * no network, lib/isolation); everything else is plain text. Transcript file links and the
 * paths of file edits open here.
 */

function errorText(e: unknown): string {
  if (e instanceof RpcFailure) {
    if (e.error.code === "unsupported") return "This thread is not in a project, so it has no files to open.";
    if (e.error.code === "not_found") return "No such file in this thread's directory.";
    if (e.error.code === "forbidden") return e.error.message;
  }
  return (e as Error).message;
}

function formatSize(n: number): string {
  if (n < 1024) return `${n} B`;
  if (n < 1024 * 1024) return `${(n / 1024).toFixed(1)} KB`;
  return `${(n / 1024 / 1024).toFixed(1)} MB`;
}

/** Static isolated preview of untrusted HTML/SVG. */
function IsolatedPreview(props: { html: string; title: string }) {
  let host!: HTMLDivElement;
  createEffect(() => {
    const frame = createIsolatedFrame(props.html, {}, props.title);
    host.replaceChildren(frame);
    onCleanup(() => frame.remove());
  });
  return <div class="isolated-frame-wrap files-frame" ref={host} />;
}

function FileBodyView(props: { file: FileContent; raw: boolean; id: string; onLink: (path: string) => void }) {
  const view = () => viewOf(props.file.path, props.file.mime);
  const onClick = (e: MouseEvent) => {
    const a = (e.target as Element | null)?.closest?.("a[href]");
    const target = fromFileHref(a?.getAttribute("href"));
    if (!target) return;
    e.preventDefault();
    props.onLink(resolveRelative(props.file.path, target));
  };
  return (
    <Switch>
      <Match when={props.file.body.type === "binary"}>
        <p class="muted pad">Binary file ({formatSize(props.file.size)}, {props.file.mime}); not shown.</p>
      </Match>
      <Match when={props.file.body.type === "too_large" && props.file.body}>
        {(b) => (
          <p class="muted pad">
            This file is {formatSize(props.file.size)}, over the {formatSize((b() as { limit: number }).limit)} viewing limit.
          </p>
        )}
      </Match>
      <Match when={props.file.body.type === "text" && (props.file.body as { text: string }).text} keyed>
        {(text) => (
          <Switch fallback={<pre class="files-text">{text}</pre>}>
            <Match when={!props.raw && view() === "markdown"}>
              <div class="files-md" onClick={onClick}>
                <Markdown id={props.id} text={text} final />
              </div>
            </Match>
            <Match when={!props.raw && (view() === "html" || view() === "svg")}>
              <IsolatedPreview html={text} title={`${props.file.path} (isolated preview)`} />
            </Match>
          </Switch>
        )}
      </Match>
      <Match when={props.file.body.type === "text"}>
        <p class="muted pad">Empty file.</p>
      </Match>
    </Switch>
  );
}

export function FilesPanel(props: Partial<ThreadContext>) {
  const current = () => (props.env && props.threadId ? threadFile(props.env.id, props.threadId) : null);
  const open = (path: string) => {
    if (props.env && props.threadId && path.trim()) setThreadFile(props.env.id, props.threadId, path.trim());
  };
  const [draft, setDraft] = createSignal("");
  createEffect(() => setDraft(current() ?? ""));
  const [raw, setRaw] = createSignal(false);
  const [tick, setTick] = createSignal(0);
  // Errors come back as values: an errored resource throws on every read, and the toolbar and
  // meta line read it outside the body's Switch.
  const [result] = createResource(
    () => {
      const env = props.env;
      const path = current();
      return env?.state() === "connected" && props.threadId && path ? { env, thread: props.threadId, path, tick: tick() } : null;
    },
    async ({ env, thread, path }) => {
      try {
        const ok = await env.call({ type: "file.read", thread_id: thread, path }, { quiet: true });
        if (ok.type !== "file") throw new Error(`The machine sent an unexpected reply (${ok.type}); it may run a different tandem version`);
        return { file: ok.file, error: null };
      } catch (error) {
        return { file: null, error: error as unknown };
      }
    },
  );
  const loaded = () => result.latest?.file ?? null;
  const failure = () => result.latest?.error ?? null;
  /** Paths this thread's agents edited, newest first, for quick opening. */
  const changed = createMemo(() => {
    if (!props.env || !props.threadId) return [];
    const t = props.env.thread(props.threadId);
    const seen = new Set<string>();
    const out: string[] = [];
    const order = t.order();
    for (let i = order.length - 1; i >= 0; i--) {
      const item = t.item(order[i]!);
      if (item?.kind !== "file_change") continue;
      for (const p of item.meta().paths ?? []) {
        if (!seen.has(p)) {
          seen.add(p);
          out.push(p);
        }
      }
    }
    return out;
  });
  const renderable = () => {
    const f = loaded();
    return !!f && f.body.type === "text" && viewOf(f.path, f.mime) !== "text";
  };

  return (
    <div class="files-panel" data-thread={props.threadId}>
      <header class="files-toolbar">
        <form
          class="files-open"
          onSubmit={(e) => {
            e.preventDefault();
            open(draft());
          }}
        >
          <input
            class="input files-path"
            aria-label="File path"
            placeholder="Path in this thread, e.g. docs/PLAN.md"
            value={draft()}
            onInput={(e) => setDraft(e.currentTarget.value)}
          />
        </form>
        <Show when={renderable()}>
          <div class="segmented" role="tablist" aria-label="File view">
            <button type="button" role="tab" aria-selected={!raw()} classList={{ active: !raw() }} onClick={() => setRaw(false)}>
              Rendered
            </button>
            <button type="button" role="tab" aria-selected={raw()} classList={{ active: raw() }} onClick={() => setRaw(true)}>
              Raw
            </button>
          </div>
        </Show>
        <Button size="sm" variant="ghost" aria-label="Reload file" title="Reload" disabled={!current()} onClick={() => setTick((t) => t + 1)}>
          ↻
        </Button>
      </header>
      <Show when={loaded()}>
        {(f) => (
          <div class="files-meta small muted">
            <span class="files-name" title={f().path}>
              {f().path}
            </span>
            <span>{formatSize(f().size)}</span>
          </div>
        )}
      </Show>
      <div class="files-body">
        <Switch>
          <Match when={!props.env || !props.threadId}>
            <p class="muted pad">No thread.</p>
          </Match>
          <Match when={!current()}>
            <div class="pad">
              <p class="muted">Open a file by path, or click a file link in the transcript.</p>
              <Show when={changed().length > 0}>
                <h3 class="files-heading small">Edited in this thread</h3>
                <ul class="files-list">
                  <For each={changed()}>
                    {(p) => (
                      <li>
                        <button type="button" class="link-button file-link" onClick={() => open(p)}>
                          {p}
                        </button>
                      </li>
                    )}
                  </For>
                </ul>
              </Show>
            </div>
          </Match>
          <Match when={failure()}>{(e) => <p class="muted pad">{errorText(e())}</p>}</Match>
          <Match when={result.loading && !result.latest}>
            <p class="muted pad">Loading…</p>
          </Match>
          <Match when={loaded()}>
            {(f) => <FileBodyView file={f()} raw={raw()} id={`file:${props.env!.id}:${props.threadId}:${f().path}`} onLink={open} />}
          </Match>
        </Switch>
      </div>
    </div>
  );
}

export function register(): void {
  registerPanel({ id: "files", slot: "thread-aside", title: "Files", order: 25, component: FilesPanel });
}
