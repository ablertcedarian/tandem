import { A, type RouteDefinition, type RouteSectionProps, Router, useNavigate, useParams } from "@solidjs/router";
import { createEffect, createMemo, createSignal, For, type JSX, Match, on, onCleanup, onMount, Show, Switch } from "solid-js";
import { Dynamic } from "solid-js/web";
import { Button, ContextMenuHost, EditableTitle, EmptyState, Icon, installContextMenuGuard, Kbd, OrbitMark, Toaster, useShortcut } from "../ui";
import type { Environment } from "../state/environment";
import { roleIn } from "../state/roles";
import { renameThread } from "./actions";
import { useEnvironments } from "./context";
import { allSettingsPages, extraRoutes, panelsFor, requestedAside, type ThreadContext } from "./extensions";
import { isPhone } from "./layout";
import { PhoneHome, PhoneLayout, PhoneThreadView } from "./phone/PhoneShell";
import { useAppShortcuts } from "./shortcuts";
import { asideWidth, type PaneWidth, terminalWidth } from "./pane-width";
import { SIDEBAR_DEFAULT, setSidebarWidth, sidebarWidth, startSidebarDrag, toggleSidebar } from "./sidebar-width";

function Slot(props: { slot: Parameters<typeof panelsFor>[0]; ctx?: ThreadContext }) {
  return <For each={panelsFor(props.slot)}>{(p) => <Dynamic component={p.component} {...(props.ctx ?? {})} />}</For>;
}

/** M5: the phone shell replaces the desktop layout on phones and narrow windows (`layout.ts`). */
function Layout(props: RouteSectionProps) {
  return (
    <Show when={!isPhone()} fallback={<PhoneLayout {...props} />}>
      <DesktopLayout {...props} />
    </Show>
  );
}

function DesktopLayout(props: RouteSectionProps) {
  const navigate = useNavigate();
  useShortcut({ key: ",", mod: true }, () => navigate("/settings"));
  const keys = useAppShortcuts();
  onMount(() => onCleanup(installContextMenuGuard()));
  return (
    <div class="app" classList={{ "sidebar-hidden": keys.sidebarHidden() }} style={{ "--sidebar-width": `${sidebarWidth()}px` }}>
      <aside class="sidebar" aria-label="Threads">
        <div
          class="sidebar-resize"
          role="separator"
          aria-orientation="vertical"
          aria-label="Resize sidebar"
          title="Drag to resize · double-click to reset"
          onPointerDown={(e) => startSidebarDrag(e, (e.currentTarget.parentElement as HTMLElement).getBoundingClientRect().left)}
          onDblClick={() => setSidebarWidth(SIDEBAR_DEFAULT)}
        />
        <header class="sidebar-header">
          <A href="/" class="brand">
            <OrbitMark />
            <span class="brand-name">tandem</span>
          </A>
          <span class="sidebar-actions">
            <button type="button" class="icon-link" title="Collapse sidebar (⌘B)" aria-label="Collapse sidebar" onClick={toggleSidebar}>
              <Icon name="chevron-left" />
            </button>
            <A href="/diagnostics" class="icon-link" title="Diagnostics" aria-label="Diagnostics">
              <Icon name="pulse" />
            </A>
            <A href="/settings" class="icon-link" title="Settings" aria-label="Settings">
              <Icon name="sliders" />
            </A>
          </span>
        </header>
        <div class="sidebar-body">
          <Slot slot="sidebar" />
        </div>
        <footer class="sidebar-footer">
          <Kbd keys={["Mod", "K"]} /> search · <Kbd keys={["Mod", "/"]} /> shortcuts
        </footer>
      </aside>
      <Show when={keys.sidebarHidden()}>
        <nav class="sidebar-rail" aria-label="Collapsed sidebar">
          <button type="button" class="icon-link" title="Show sidebar (⌘B)" aria-label="Show sidebar" onClick={toggleSidebar}>
            <Icon name="chevron-right" />
          </button>
          <A href="/" class="icon-link rail-brand" title="Home" aria-label="Home">
            <OrbitMark />
          </A>
        </nav>
      </Show>
      <main class="main">{props.children}</main>
      {keys.dialog()}
      <Toaster />
      <ContextMenuHost />
    </div>
  );
}

function Home() {
  return (
    <Show when={!isPhone()} fallback={<PhoneHome />}>
      <div class="page home">
        <Slot slot="home" />
      </div>
    </Show>
  );
}

function ThreadView() {
  return (
    <Show when={!isPhone()} fallback={<PhoneThreadView />}>
      <DesktopThreadView />
    </Show>
  );
}

function DesktopThreadView() {
  const params = useParams<{ env: string; thread: string }>();
  const envs = useEnvironments();
  const ctx = createMemo<ThreadContext | null>(() => {
    const env = envs.list().find((e) => e.id === params.env);
    return env ? { env, threadId: params.thread } : null;
  });
  const asides = () => panelsFor("thread-aside");
  const [aside, setAside] = createSignal<string | null>(null);
  const activeAside = () => asides().find((p) => p.id === aside()) ?? null;
  // Features open a panel through `openAside` (the side chat from the composer, ⌘⇧B).
  createEffect(on(requestedAside, (r) => r && setAside(r.id), { defer: true }));
  const [bottomOpen, setBottomOpen] = createSignal(false);
  useShortcut({ key: "`", mod: true }, () => setBottomOpen((o) => !o));

  return (
    <Show when={ctx()} keyed fallback={<div class="page empty"><EmptyState title="Lost in space">Unknown environment.</EmptyState></div>}>
      {(c) => (
        <div class="thread-view" classList={{ "has-aside": !!activeAside() }} data-status={c.env.thread(c.threadId).summary()?.status}>
          <section class="thread-column">
            <header class="thread-header">
              <ThreadTitle env={c.env} threadId={c.threadId} />
              <Slot slot="thread-header" ctx={c} />
              <nav class="thread-tools" aria-label="Thread panels">
                <For each={asides()}>
                  {(p) => (
                    <Button
                      variant={aside() === p.id ? "primary" : "ghost"}
                      size="sm"
                      aria-pressed={aside() === p.id}
                      onClick={() => setAside(aside() === p.id ? null : p.id)}
                    >
                      {p.title}
                    </Button>
                  )}
                </For>
                <Button variant={bottomOpen() ? "primary" : "ghost"} size="sm" onClick={() => setBottomOpen((o) => !o)}>
                  Terminal
                </Button>
              </nav>
            </header>
            <div class="thread-main">
              <Slot slot="thread-main" ctx={c} />
            </div>
            <div class="thread-footer">
              <Slot slot="thread-footer" ctx={c} />
            </div>
          </section>
          {/* The terminal splits the view vertically, to the right of the thread, never below. */}
          <Show when={bottomOpen()}>
            <div class="thread-bottom thread-split" style={{ "flex-basis": `${terminalWidth.width()}px` }}>
              <PaneResize pane={terminalWidth} label="Resize terminal" />
              <PanelHead title="Terminal" onClose={() => setBottomOpen(false)} />
              <div class="side-panel-body">
                <Slot slot="thread-bottom" ctx={c} />
              </div>
            </div>
          </Show>
          <Show when={activeAside()} keyed>
            {(p) => (
              <aside class="thread-aside" aria-label={p.title} style={{ "flex-basis": `${asideWidth.width()}px` }}>
                <PaneResize pane={asideWidth} label={`Resize ${p.title}`} />
                <PanelHead title={p.title} onClose={() => setAside(null)} />
                <div class="side-panel-body">
                  <Dynamic component={p.component} {...c} />
                </div>
              </aside>
            )}
          </Show>
        </div>
      )}
    </Show>
  );
}

/** Drag handle on a right-hand panel's left edge; double-click resets the width. */
function PaneResize(props: { pane: PaneWidth; label: string }) {
  return (
    <div
      class="pane-resize"
      role="separator"
      aria-orientation="vertical"
      aria-label={props.label}
      aria-valuenow={props.pane.width()}
      title="Drag to resize · double-click to reset"
      onPointerDown={(e) => props.pane.startDrag(e)}
      onDblClick={() => props.pane.reset()}
    />
  );
}

/** Title bar of a right-hand panel, with its close button. */
function PanelHead(props: { title: string; onClose: () => void }) {
  return (
    <header class="side-panel-head">
      <span>{props.title}</span>
      <button type="button" class="icon-button" aria-label={`Close ${props.title}`} title="Close" onClick={props.onClose}>
        <Icon name="close" size={14} />
      </button>
    </header>
  );
}

function SettingsView() {
  const params = useParams<{ page?: string }>();
  const pages = allSettingsPages;
  const current = () => pages().find((p) => p.id === params.page) ?? pages()[0];
  const groups = ["device", "daemon", "project"] as const;
  return (
    <div class="settings">
      <nav class="settings-nav" aria-label="Settings">
        <For each={groups}>
          {(g) => (
            <Show when={pages().some((p) => p.scope === g)}>
              <h3 class="settings-group">{g}</h3>
              <For each={pages().filter((p) => p.scope === g)}>
                {(p) => (
                  <A href={`/settings/${p.id}`} class="settings-link" classList={{ active: current()?.id === p.id }}>
                    {p.title}
                  </A>
                )}
              </For>
            </Show>
          )}
        </For>
      </nav>
      <section class="settings-page">
        <Switch>
          <Match when={current()} keyed>
            {(p) => (
              <>
                <h1>{p.title}</h1>
                <Dynamic component={p.component} />
              </>
            )}
          </Match>
        </Switch>
      </section>
    </div>
  );
}

/** Features register their routes before the app mounts, so the table is read once. */
export function App(): JSX.Element {
  const routes: RouteDefinition[] = [
    { path: "/", component: Home },
    { path: "/e/:env/t/:thread", component: ThreadView },
    { path: "/settings/:page?", component: SettingsView },
    ...extraRoutes().map((r) => ({ path: r.path, component: r.component })),
    { path: "*", component: () => <div class="page empty"><EmptyState title="Lost in space">Nothing here.</EmptyState></div> },
  ];
  return <Router root={Layout}>{routes}</Router>;
}

/** The thread header's title; the owner clicks it to rename in place. */
function ThreadTitle(props: { env: Environment; threadId: string }) {
  const [editing, setEditing] = createSignal(false);
  const title = () => props.env.thread(props.threadId).summary()?.title || "Untitled";
  const canEdit = () => roleIn(props.env.welcome(), props.threadId) === "owner";
  return (
    <h1 class="thread-title" classList={{ "is-editing": editing() }}>
      <EditableTitle value={title()} editing={editing()} onEdit={setEditing} onSave={(t) => void renameThread(props.env, props.threadId, t)} label="Thread title" class="thread-title-input">
        <Show when={canEdit()} fallback={title()}>
          <button type="button" class="thread-title-button" title="Rename" onClick={() => setEditing(true)}>
            {title()}
          </button>
        </Show>
      </EditableTitle>
    </h1>
  );
}
