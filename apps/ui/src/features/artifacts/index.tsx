import { createEffect, createMemo, createResource, createSignal, For, Match, onCleanup, Show, Switch } from "solid-js";
import { bindHost, createIsolatedFrame } from "../../lib/isolation/frame";
import { openThreadArtifact, registerPanel, setThreadArtifact, type ThreadContext, threadArtifact } from "../../shell/extensions";
import type { Environment } from "../../state/environment";
import type { ThreadModel } from "../../state/thread";
import { Button, Icon } from "../../ui";
import { Markdown } from "../transcript/Markdown";
import { canOpenInBrowser, copyArtifact, downloadArtifact, downloadLabel, openArtifactInBrowser } from "./export";
import { type Artifact, type ArtifactType, fileNameOf, mimeOf, resolveVersions } from "./model";
import { threadArtifacts } from "./thread";
import "./artifacts.css";

/**
 * Artifacts pane (thread-aside; a full-screen sheet on the phone): one artifact of the thread
 * at a time, with its versions, a rendered view and its source, and copy / download / open in
 * browser. HTML runs only inside the isolated frame host (lib/isolation: sandboxed, opaque
 * origin, no network); SVG renders in a static isolated frame; Markdown like transcript text.
 * Without a selection it lists the thread's artifacts. Detection lives in `model.ts`.
 */

const TYPE_LABEL: Record<ArtifactType, string> = { html: "HTML", svg: "SVG", markdown: "Markdown" };

/** The rendered view of HTML/SVG: a fresh isolated frame per content. */
function FrameView(props: { content: string; type: ArtifactType; title: string; onLink: (url: string) => void }) {
  let host!: HTMLDivElement;
  createEffect(() => {
    const scripts = props.type === "html";
    const frame = createIsolatedFrame(props.content, { scripts }, `${props.title} (isolated)`);
    const unbind = bindHost(frame, { openLink: (url) => props.onLink(url) });
    host.replaceChildren(frame);
    onCleanup(() => {
      unbind();
      frame.remove();
    });
  });
  return <div class="artifact-frame" classList={{ "artifact-frame-svg": props.type === "svg" }} ref={host} />;
}

/** The newest content on disk, for versions the items alone cannot rebuild (Codex edits, `Edit` without a base). */
function useDiskContent(env: () => Environment | undefined, threadId: () => string | undefined, artifact: () => Artifact | undefined) {
  const need = createMemo(() => {
    const a = artifact();
    if (!a?.path) return null;
    const last = a.versions[a.versions.length - 1];
    // A running edit has not written the file yet.
    if (!last || last.status !== "completed") return null;
    if (resolveVersions(a.versions).every((c) => c !== null)) return null;
    return `${a.path}\u0000${last.itemId}`;
  });
  const [disk] = createResource(
    () => {
      const e = env();
      const id = threadId();
      const key = need();
      return e?.state() === "connected" && id && key ? { e, id, path: key.split("\u0000")[0]!, key } : null;
    },
    async ({ e, id, path }) => {
      try {
        const ok = await e.call({ type: "file.read", thread_id: id, path }, { quiet: true });
        if (ok.type === "file" && ok.file.body.type === "text") return { text: ok.file.body.text, error: null };
        return { text: null, error: ok.type === "file" ? "The file is not text, or too large to show." : `The machine sent an unexpected reply (${ok.type}); it may run a different tandem version` };
      } catch (err) {
        return { text: null, error: (err as Error).message };
      }
    },
  );
  return disk;
}

function ArtifactList(props: { artifacts: Artifact[]; onOpen: (key: string) => void }) {
  return (
    <div class="pad">
      <Show when={props.artifacts.length > 0} fallback={<p class="muted">No artifacts in this thread yet. Pages, SVGs and documents the agent writes show up here.</p>}>
        <ul class="artifact-list">
          <For each={[...props.artifacts].reverse()}>
            {(a) => (
              <li>
                <button type="button" class="artifact-list-item" onClick={() => props.onOpen(a.key)}>
                  <Icon name="artifact" size={14} />
                  <span class="artifact-list-title">{a.title}</span>
                  <span class="badge muted">{TYPE_LABEL[a.type]}</span>
                  <Show when={a.versions.length > 1}>
                    <span class="small muted">{a.versions.length} versions</span>
                  </Show>
                </button>
              </li>
            )}
          </For>
        </ul>
      </Show>
    </div>
  );
}

function ArtifactView(props: { env?: Environment; threadId?: string; artifact: Artifact; version: number | null; onVersion: (v: number | null) => void; onBack: () => void }) {
  const a = () => props.artifact;
  const count = () => a().versions.length;
  const index = () => Math.min(props.version ?? count() - 1, count() - 1);
  const disk = useDiskContent(
    () => props.env,
    () => props.threadId,
    () => props.artifact,
  );
  const contents = createMemo(() => resolveVersions(a().versions, disk.latest?.text ?? null));
  const content = () => contents()[index()] ?? null;
  const [source, setSource] = createSignal(false);
  const [link, setLink] = createSignal<string | null>(null);
  const name = () => fileNameOf(a());
  const step = (d: number) => {
    const next = index() + d;
    if (next < 0 || next >= count()) return;
    props.onVersion(next === count() - 1 ? null : next);
  };
  const latestRunning = () => a().versions[index()]?.status === "in_progress";

  return (
    <div class="artifact-view">
      <header class="artifact-toolbar">
        <Button size="sm" variant="ghost" aria-label="All artifacts" title="All artifacts" onClick={() => props.onBack()}>
          <Icon name="chevron-left" size={14} />
        </Button>
        <div class="artifact-heading">
          <span class="artifact-title" title={a().path ?? a().title}>
            {a().title}
          </span>
          <span class="small muted">
            {TYPE_LABEL[a().type]}
            <Show when={latestRunning()}> · writing…</Show>
          </span>
        </div>
        <Show when={count() > 1}>
          <div class="artifact-versions" role="group" aria-label="Version">
            <Button size="sm" variant="ghost" aria-label="Previous version" disabled={index() === 0} onClick={() => step(-1)}>
              <Icon name="chevron-left" size={12} />
            </Button>
            <span class="small" data-testid="artifact-version">
              v{index() + 1} of {count()}
            </span>
            <Button size="sm" variant="ghost" aria-label="Next version" disabled={index() === count() - 1} onClick={() => step(1)}>
              <Icon name="chevron-right" size={12} />
            </Button>
          </div>
        </Show>
      </header>
      <div class="artifact-actions" role="toolbar" aria-label="Artifact actions">
        <div class="segmented" role="tablist" aria-label="Artifact view">
          <button type="button" role="tab" aria-selected={!source()} classList={{ active: !source() }} onClick={() => setSource(false)}>
            Preview
          </button>
          <button type="button" role="tab" aria-selected={source()} classList={{ active: source() }} onClick={() => setSource(true)}>
            Source
          </button>
        </div>
        <div class="artifact-buttons">
          <Button size="sm" variant="ghost" disabled={content() === null} onClick={() => void copyArtifact(content()!)}>
            Copy
          </Button>
          <Button size="sm" variant="ghost" disabled={content() === null} onClick={() => void downloadArtifact(name(), content()!, mimeOf(a().type))}>
            {downloadLabel()}
          </Button>
          <Show when={canOpenInBrowser(a().type)}>
            <Button size="sm" variant="ghost" disabled={content() === null} title="Open in a browser tab, outside tandem" onClick={() => void openArtifactInBrowser(name(), content()!, a().type)}>
              Open in browser
            </Button>
          </Show>
        </div>
      </div>
      <Show when={link()}>
        {(url) => (
          <div class="artifact-link-bar" role="alertdialog" aria-label="Open link">
            <span class="small">
              The page wants to open <code>{url()}</code>
            </span>
            <span class="spacer" />
            <Button
              size="sm"
              onClick={() => {
                props.env?.ports.openExternal(url());
                setLink(null);
              }}
            >
              Open
            </Button>
            <Button size="sm" variant="ghost" onClick={() => setLink(null)}>
              Cancel
            </Button>
          </div>
        )}
      </Show>
      <div class="artifact-body">
        <Switch>
          <Match when={content() === null && disk.loading}>
            <p class="muted pad">Loading…</p>
          </Match>
          <Match when={content() === null}>
            <p class="muted pad">
              <Show when={index() === count() - 1} fallback="This version's content is not available: only the newest version of an edited file can be read back.">
                {disk.latest?.error ?? (latestRunning() ? "The agent is still writing this file." : "The content is not available.")}
              </Show>
            </p>
          </Match>
          <Match when={source()}>
            <pre class="artifact-source">{content()}</pre>
          </Match>
          <Match when={a().type === "markdown"}>
            <div class="artifact-md">
              <Markdown id={`artifact:${props.threadId}:${a().key}:${index()}`} text={content()!} final={!latestRunning()} />
            </div>
          </Match>
          <Match when={content()} keyed>
            {(c) => <FrameView content={c} type={a().type} title={a().title} onLink={setLink} />}
          </Match>
        </Switch>
      </div>
    </div>
  );
}

export function ArtifactsPanel(props: Partial<ThreadContext>) {
  const thread = createMemo<ThreadModel | null>(() => (props.env && props.threadId ? props.env.thread(props.threadId) : null));
  const all = createMemo(() => {
    const t = thread();
    return t ? threadArtifacts(t)() : null;
  });
  const selection = () => (props.env && props.threadId ? threadArtifact(props.env.id, props.threadId) : null);
  const selected = () => {
    const s = selection();
    return s ? all()?.byKey.get(s.key) : undefined;
  };
  const select = (key: string | null, version: number | null = null) => {
    if (props.env && props.threadId) setThreadArtifact(props.env.id, props.threadId, key ? { key, version } : null);
  };
  return (
    <div class="artifacts-panel" data-thread={props.threadId}>
      <Show when={selected()} keyed fallback={<ArtifactList artifacts={all()?.artifacts ?? []} onOpen={(k) => select(k)} />}>
        {(a) => <ArtifactView env={props.env} threadId={props.threadId} artifact={a} version={selection()?.version ?? null} onVersion={(v) => select(a.key, v)} onBack={() => select(null)} />}
      </Show>
    </div>
  );
}

/**
 * The card a transcript row shows for each artifact the item produced a version of: title,
 * type, which version, and a click that opens it in the pane (an older version stays put; the
 * newest follows later updates).
 */
export function ArtifactCards(props: { env: Environment | null; thread: ThreadModel; itemId: string }) {
  const data = () => threadArtifacts(props.thread)();
  const keys = () => data().byItem.get(props.itemId) ?? [];
  return (
    <Show when={keys().length > 0}>
      <div class="artifact-cards">
        <For each={keys()}>
          {(key) => {
            const a = () => data().byKey.get(key);
            const at = () => a()?.versions.findIndex((v) => v.itemId === props.itemId) ?? -1;
            const latest = () => !!a() && at() === a()!.versions.length - 1;
            const open = () => props.env && openThreadArtifact(props.env.id, props.thread.id, key, latest() ? null : at());
            return (
              <Show when={a()}>
                {(art) => (
                  <button type="button" class="artifact-card" data-testid="artifact-card" disabled={!props.env} onClick={open} title={`Open ${art().title}`}>
                    <span class="artifact-card-icon" aria-hidden="true">
                      <Icon name="artifact" size={18} />
                    </span>
                    <span class="artifact-card-text">
                      <span class="artifact-card-title">{art().title}</span>
                      <span class="small muted">
                        {TYPE_LABEL[art().type]}
                        <Show when={art().versions.length > 1}>
                          {" "}
                          · v{at() + 1}
                          <Show when={latest()} fallback={` of ${art().versions.length}`}>
                            {" "}
                            (latest)
                          </Show>
                        </Show>
                      </span>
                    </span>
                    <span class="artifact-card-open small">Open</span>
                  </button>
                )}
              </Show>
            );
          }}
        </For>
      </div>
    </Show>
  );
}

export function register(): void {
  registerPanel({ id: "artifacts", slot: "thread-aside", title: "Artifacts", order: 24, component: ArtifactsPanel });
}
