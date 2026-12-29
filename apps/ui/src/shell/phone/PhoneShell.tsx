import { openRewind } from "../../features/transcript/RewindDialog";
import { A, type RouteSectionProps, useLocation, useNavigate, useParams } from "@solidjs/router";
import { createEffect, createMemo, createSignal, For, type JSX, on, onCleanup, onMount, Show } from "solid-js";
import { Dynamic } from "solid-js/web";
import type { ProjectInfo, ThreadSummary } from "../../gen/proto";
import type { Environment } from "../../state/environment";
import { describeOp, offlineQueue, type QueuedOp } from "../../state/offline";
import { activeRoute } from "../../state/active-route";
import { routeHost, VIA_LABEL } from "../../features/network/model";
import { AddProjectDialog, DeleteThreadDialog, RemoveProjectDialog, RenameProjectDialog } from "../../features/threads/dialogs";
import { Button, Dialog, EmptyState, Icon, OrbitMark, Toaster } from "../../ui";
import { createThread, setArchived, setPinned } from "../actions";
import { threadPath, useEnvironments } from "../context";
import { panelsFor, requestedAside, type PanelDef, type ThreadContext } from "../extensions";
import { fixedRowWindow } from "./rows";
import "./phone.css";

/**
 * The phone shell (`docs/M5-INTERFACES.md` §10, SPEC §10.7): one screen at a time. The home
 * screen is the thread list of every environment (virtualized: only the rows in view exist);
 * a thread screen is the transcript (virtualized by the transcript feature) with the composer,
 * the request dock and the offline queue under it, and the side panels (approvals, diff, share,
 * terminal, model and mode) as full-screen sheets. Features are the same as on desktop; only
 * where the shell puts their panels changes.
 */

const STATE_LABEL: Record<string, string> = {
  offline: "offline",
  connecting: "connecting",
  handshaking: "connecting",
  connected: "connected",
  reconnecting: "reconnecting",
};

/** Sidebar-slot panels that are coordinators (dialogs, notifications, push), not the list. */
const LIST_PANELS = new Set(["threads"]);

export function PhoneLayout(props: RouteSectionProps) {
  const location = useLocation();
  const navigate = useNavigate();
  // Home and thread screens have their own bars; every other page gets a back bar.
  const plain = () => location.pathname !== "/" && !location.pathname.startsWith("/e/");
  return (
    <div class="phone-app" data-layout="phone">
      <Show when={plain()}>
        <header class="phone-bar">
          <Button variant="ghost" size="sm" aria-label="Back" onClick={() => navigate("/")}>
            <Icon name="chevron-left" size={14} /> Threads
          </Button>
        </header>
      </Show>
      {props.children}
      {/* Coordinators stay mounted on every screen (askpass dialogs, notifications, push). */}
      <div class="phone-coordinators">
        <For each={panelsFor("sidebar").filter((p) => !LIST_PANELS.has(p.id))}>{(p) => <Dynamic component={p.component} />}</For>
      </div>
      <Toaster />
    </div>
  );
}

function relTime(ms: number, now: number): string {
  const s = Math.max(0, Math.round((now - ms) / 1000));
  if (s < 60) return "now";
  if (s < 3600) return `${Math.floor(s / 60)}m`;
  if (s < 86400) return `${Math.floor(s / 3600)}h`;
  return `${Math.floor(s / 86400)}d`;
}

type Row = { kind: "env"; env: Environment } | { kind: "thread"; env: Environment; t: ThreadSummary } | { kind: "empty"; env: Environment };

const ENV_ROW = 44;
const THREAD_ROW = 60;

/** Every environment's threads in one virtualized list (rows have two fixed heights). */
function PhoneThreadList() {
  const envs = useEnvironments();
  const rows = createMemo<Row[]>(() =>
    envs.list().flatMap((env): Row[] => {
      const threads = env.threadList();
      return [{ kind: "env", env }, ...(threads.length ? threads.map((t): Row => ({ kind: "thread", env, t })) : [{ kind: "empty", env } as Row])];
    }),
  );
  const heights = createMemo(() => rows().map((r) => (r.kind === "thread" ? THREAD_ROW : ENV_ROW)));
  const [scrollTop, setScrollTop] = createSignal(0);
  const [viewport, setViewport] = createSignal(600);
  const [now, setNow] = createSignal(Date.now());
  let el!: HTMLDivElement;
  onMount(() => {
    setViewport(el.clientHeight);
    const ro = new ResizeObserver(() => setViewport(el.clientHeight));
    ro.observe(el);
    const tick = setInterval(() => setNow(Date.now()), 30_000);
    onCleanup(() => {
      ro.disconnect();
      clearInterval(tick);
    });
  });
  const win = createMemo(() => fixedRowWindow(heights(), scrollTop(), viewport(), 6));
  const keyOf = (r: Row) => (r.kind === "thread" ? `${r.env.id}/${r.t.thread_id}` : `${r.kind}:${r.env.id}`);
  const visible = createMemo(() => win().indices.map((i) => ({ i, row: rows()[i]!, top: win().offsets[i]! })));
  return (
    <div class="phone-list" ref={el} onScroll={(e) => setScrollTop(e.currentTarget.scrollTop)} role="list" aria-label="Threads" data-testid="phone-thread-list">
      <div class="phone-list-spacer" style={{ height: `${win().total}px` }}>
        <For each={visible()}>
          {(v) => (
            <div class="phone-row-slot" role="listitem" style={{ transform: `translateY(${v.top}px)`, height: `${heights()[v.i]}px` }} data-key={keyOf(v.row)}>
              {(() => {
                const r = v.row;
                if (r.kind === "env") return <EnvRow env={r.env} />;
                if (r.kind === "empty") return <p class="muted small phone-empty">No threads yet.</p>;
                return (
                  <A href={threadPath(r.env.id, r.t.thread_id)} class="phone-thread" data-thread={r.t.thread_id}>
                    <span class="phone-thread-title">
                      <Show when={r.t.pinned_ms != null}>
                        <span class="phone-pin" role="img" aria-label="Pinned">
                          <Icon name="pin" size={12} />
                        </span>
                      </Show>
                      {r.t.title || "Untitled"}
                    </span>
                    <span class="phone-thread-meta">
                      <Show when={r.t.status !== "idle"}>
                        <span class={`badge status-${r.t.status}`}>{r.t.status.replaceAll("_", " ")}</span>
                      </Show>
                      <Show when={r.env.projects().find((p) => p.project_id === r.t.project_id)}>{(p) => <span class="muted">{p().name}</span>}</Show>
                      <span class="muted">{relTime(r.t.updated_ms, now())}</span>
                    </span>
                  </A>
                );
              })()}
            </div>
          )}
        </For>
      </div>
      <Show when={envs.list().length === 0}>
        <div class="phone-empty-state">
          <EmptyState compact title="Ready for launch">
            No environments yet.
          </EmptyState>
          <A href="/join" class="btn btn-primary btn-md">
            Pair with your daemon
          </A>
        </div>
      </Show>
    </div>
  );
}

function EnvRow(props: { env: Environment }) {
  const navigate = useNavigate();
  const pending = () => offlineQueue(props.env.id).pending().length;
  const [picking, setPicking] = createSignal(false);
  const [adding, setAdding] = createSignal(false);
  const [renaming, setRenaming] = createSignal<ProjectInfo | null>(null);
  const [removing, setRemoving] = createSignal<ProjectInfo | null>(null);
  /** One dialog at a time: the list closes before the next opens. */
  const swap = (open: () => void) => {
    setPicking(false);
    open();
  };
  const start = (projectId: string | null) => {
    setPicking(false);
    void createThread(props.env, projectId).then((id) => id && navigate(threadPath(props.env.id, id)));
  };
  return (
    <div class="phone-env" data-env={props.env.id} data-state={props.env.state()}>
      <span class={`dot dot-${props.env.state()}`} title={props.env.lastError() ?? STATE_LABEL[props.env.state()]} />
      <span class="phone-env-label">{props.env.label}</span>
      <span class="muted small" data-testid="env-state">
        {STATE_LABEL[props.env.state()]}
      </span>
      <Show when={props.env.state() === "connected" && activeRoute(props.env.id)}>
        {(r) => (
          <span class="muted small phone-env-route" data-testid="env-route" data-route={r().url} title={r().url}>
            {VIA_LABEL[r().via]} · {routeHost(r().url)}
          </span>
        )}
      </Show>
      <Show when={pending() > 0}>
        <span class="badge phone-pending-badge" title="Waiting to send">
          {pending()} queued
        </span>
      </Show>
      <span class="spacer" />
      <Show when={props.env.state() === "offline" || props.env.state() === "reconnecting"}>
        <Button
          size="sm"
          variant="ghost"
          onClick={() => {
            props.env.disconnect();
            props.env.connect();
          }}
        >
          Retry
        </Button>
      </Show>
      <Button
        size="sm"
        variant="ghost"
        aria-label={`Projects on ${props.env.label}`}
        onClick={() => setPicking(true)}
      >
        Projects
      </Button>
      <Button size="sm" variant="ghost" aria-label={`New thread on ${props.env.label}`} onClick={() => start(null)}>
        <Icon name="plus" size={16} />
      </Button>
      <Dialog open={picking()} title={`Projects on ${props.env.label}`} onClose={() => setPicking(false)}>
        <For each={props.env.projects()} fallback={<p class="muted small">No projects yet. A project is a folder your threads run in.</p>}>
          {(p) => (
            <div class="row" data-project={p.project_id}>
              <Button variant="ghost" style={{ display: "inline-flex", "align-items": "center", gap: "6px", "white-space": "nowrap" }} aria-label={`New thread in ${p.name}`} onClick={() => start(p.project_id)}>
                <Icon name="plus" size={14} /> {p.name}
              </Button>
              <span class="spacer" />
              <Button size="sm" variant="ghost" onClick={() => swap(() => setRenaming(p))}>
                Rename
              </Button>
              <Button size="sm" variant="ghost" onClick={() => swap(() => setRemoving(p))}>
                Remove
              </Button>
            </div>
          )}
        </For>
        <Button onClick={() => swap(() => setAdding(true))}>Add project</Button>
      </Dialog>
      <AddProjectDialog env={props.env} open={adding()} onClose={() => setAdding(false)} />
      <RenameProjectDialog env={props.env} project={renaming()} onClose={() => setRenaming(null)} />
      <RemoveProjectDialog env={props.env} project={removing()} onClose={() => setRemoving(null)} />
    </div>
  );
}

export function PhoneHome() {
  const envs = useEnvironments();
  return (
    <div class="phone-screen">
      <header class="phone-bar">
        <span class="brand">
          <OrbitMark />
          <span class="brand-name">tandem</span>
        </span>
        <span class="spacer" />
        <A href="/join" class="icon-link" aria-label="Join or pair" title="Join or pair">
          <Icon name="plus" size={18} />
        </A>
        <A href="/diagnostics" class="icon-link" aria-label="Diagnostics" title="Diagnostics">
          <Icon name="pulse" size={18} />
        </A>
        <A href="/settings" class="icon-link" aria-label="Settings" title="Settings">
          <Icon name="sliders" size={18} />
        </A>
      </header>
      <PhoneThreadList />
      <Show when={envs.list().length === 0}>
        <div class="phone-home-panels">
          <For each={panelsFor("home").filter((p) => p.id !== "add-machine")}>{(p) => <Dynamic component={p.component} />}</For>
        </div>
      </Show>
    </div>
  );
}

/** Mutations queued for this thread (offline queue), with the problems the user should see. */
function QueuedForThread(props: { env: Environment; threadId: string }) {
  const q = () => offlineQueue(props.env.id);
  const mine = () => q().entries().filter((e) => (e.rpc as { thread_id?: string }).thread_id === props.threadId);
  const discard = (e: QueuedOp) => {
    if (e.status !== "pending" || props.env.cancelQueued(e.opId)) q().dismiss(e.opId);
  };
  return (
    <Show when={mine().length > 0}>
      <ul class="phone-queue" aria-label="Waiting to send" data-testid="offline-queue">
        <For each={mine()}>
          {(e) => (
            <li class={`phone-queue-item is-${e.status}`} data-status={e.status}>
              <span class="phone-queue-label">{describeOp(e.rpc)}</span>
              <span class="muted small">
                {e.status === "pending" ? (props.env.state() === "connected" ? "sending…" : "waiting for connection") : (e.error ?? e.status)}
              </span>
              <Button size="sm" variant="ghost" aria-label="Discard" onClick={() => discard(e)}>
                <Icon name="close" size={14} />
              </Button>
            </li>
          )}
        </For>
      </ul>
    </Show>
  );
}

/** A sheet: one panel over the whole screen, with a title bar and Close. */
function Sheet(props: { title: string; onClose: () => void; children: JSX.Element }) {
  return (
    <div class="phone-sheet" role="dialog" aria-modal="true" aria-label={props.title}>
      <header class="phone-bar">
        <h2 class="phone-sheet-title">{props.title}</h2>
        <span class="spacer" />
        <Button variant="ghost" size="sm" onClick={props.onClose}>
          Close
        </Button>
      </header>
      <div class="phone-sheet-body">{props.children}</div>
    </div>
  );
}

/** Footer panels that open as sheets on the phone instead of sitting under the composer. */
const SHEET_FOOTERS = new Set(["selection"]);

export function PhoneThreadView() {
  const params = useParams<{ env: string; thread: string }>();
  const envs = useEnvironments();
  const navigate = useNavigate();
  const ctx = createMemo<ThreadContext | null>(() => {
    const env = envs.list().find((e) => e.id === params.env);
    return env ? { env, threadId: params.thread } : null;
  });
  const [sheet, setSheet] = createSignal<string | null>(null);
  createEffect(on(requestedAside, (r) => r && setSheet(r.id), { defer: true }));
  const sheets = (): PanelDef[] => [
    ...panelsFor("thread-footer").filter((p) => SHEET_FOOTERS.has(p.id)).map((p) => ({ ...p, title: p.id === "selection" ? "Model & mode" : p.title })),
    ...panelsFor("thread-aside"),
    ...panelsFor("thread-bottom"),
  ];
  const active = () => sheets().find((p) => p.id === sheet()) ?? null;
  const [menu, setMenu] = createSignal(false);
  const [deleting, setDeleting] = createSignal<ThreadSummary | null>(null);
  return (
    <Show when={ctx()} keyed fallback={<div class="page empty"><EmptyState title="Lost in space">Unknown environment.</EmptyState></div>}>
      {(c) => {
        const summary = () => c.env.thread(c.threadId).summary();
        const open = () => c.env.thread(c.threadId).requests().length;
        return (
          <div class="phone-screen phone-thread" data-thread-view={c.threadId}>
            <header class="phone-bar">
              <Button variant="ghost" size="sm" aria-label="Back to threads" onClick={() => navigate("/")}>
                <Icon name="chevron-left" size={18} />
              </Button>
              <div class="phone-thread-head">
                <h1 class="thread-title">{summary()?.title ?? "Thread"}</h1>
                <span class="small muted">
                  <span class={`dot dot-${c.env.state()}`} /> {c.env.label}
                  <Show when={summary() && summary()!.status !== "idle"}> · {summary()!.status.replaceAll("_", " ")}</Show>
                </span>
              </div>
              <Button variant="ghost" size="sm" aria-haspopup="menu" aria-expanded={menu()} aria-label="Thread panels" onClick={() => setMenu((m) => !m)}>
                <Icon name="more" size={18} />
                <Show when={open() > 0}>
                  <span class="phone-dot-count">{open()}</span>
                </Show>
              </Button>
            </header>
            <Show when={menu()}>
              <nav class="phone-menu" role="menu" aria-label="Thread panels">
                <For each={sheets()}>
                  {(p) => (
                    <button
                      type="button"
                      role="menuitem"
                      class="phone-menu-item"
                      onClick={() => {
                        setMenu(false);
                        setSheet(p.id);
                      }}
                    >
                      {p.title}
                    </button>
                  )}
                </For>
                <Show when={summary()}>
                  {(t) => (
                    <For
                      each={[
                        { label: "Rewind…", run: () => openRewind(c.env.id, c.threadId) },
                        { label: t().pinned_ms != null ? "Unpin" : "Pin", run: () => void setPinned(c.env, c.threadId, t().pinned_ms == null) },
                        {
                          label: t().archived_ms != null ? "Unarchive" : "Archive",
                          run: () => void setArchived(c.env, c.threadId, t().archived_ms == null),
                        },
                        { label: "Delete…", run: () => setDeleting(t()) },
                      ]}
                    >
                      {(a) => (
                        <button
                          type="button"
                          role="menuitem"
                          class="phone-menu-item"
                          onClick={() => {
                            setMenu(false);
                            a.run();
                          }}
                        >
                          {a.label}
                        </button>
                      )}
                    </For>
                  )}
                </Show>
              </nav>
            </Show>
            <div class="thread-main phone-thread-main">
              <For each={panelsFor("thread-main")}>{(p) => <Dynamic component={p.component} {...c} />}</For>
            </div>
            <div class="phone-thread-footer">
              <QueuedForThread env={c.env} threadId={c.threadId} />
              <For each={panelsFor("thread-footer").filter((p) => !SHEET_FOOTERS.has(p.id))}>{(p) => <Dynamic component={p.component} {...c} />}</For>
            </div>
            <DeleteThreadDialog env={c.env} thread={deleting()} onClose={() => setDeleting(null)} />
            <Show when={active()} keyed>
              {(p) => (
                <Sheet title={p.title} onClose={() => setSheet(null)}>
                  <Dynamic component={p.component} {...c} />
                </Sheet>
              )}
            </Show>
          </div>
        );
      }}
    </Show>
  );
}
