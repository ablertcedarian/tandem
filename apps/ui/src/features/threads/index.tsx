import { A, useNavigate, useParams } from "@solidjs/router";
import { createEffect, createMemo, createResource, createSignal, For, on, onCleanup, Show, untrack } from "solid-js";
import type { ProjectInfo, ThreadSummary } from "../../gen/proto";
import { createThread, renameThread, setArchived, setPinned } from "../../shell/actions";
import { threadPath, useEnvironments } from "../../shell/context";
import { registerPanel } from "../../shell/extensions";
import { effectivePins, type Environment } from "../../state/environment";
import { describeProgress, progressOf } from "../../state/sshprogress";
import { ancestorsOf, groupByProject, type ProjectGroup, type ThreadRowModel, threadTree } from "./model";
import { Button, Dialog, EditableTitle, Icon, Input, List, Menu, type MenuItem, openContextMenu, toast, useShortcut } from "../../ui";

export const STATE_LABEL = {
  offline: "offline",
  connecting: "connecting",
  handshaking: "connecting",
  connected: "connected",
  reconnecting: "reconnecting",
} as const;

/** The sidebar row being renamed in place, if any. */
const [editingThread, setEditingThread] = createSignal<string | null>(null);

/** Per-device sets of collapsed things (projects, threads with sub-threads), persisted. */
function persistedSet(key: string, initial: string[] = []) {
  const load = (): Set<string> => {
    try {
      const v = globalThis.localStorage?.getItem(key);
      return new Set(v ? (JSON.parse(v) as string[]) : initial);
    } catch {
      return new Set(initial);
    }
  };
  const [set, setSet] = createSignal<ReadonlySet<string>>(load());
  const toggle = (id: string, on?: boolean) => {
    const next = new Set(set());
    if (on ?? !next.has(id)) next.add(id);
    else next.delete(id);
    setSet(next);
    try {
      globalThis.localStorage?.setItem(key, JSON.stringify([...next]));
    } catch {
      /* convenience only */
    }
  };
  return [set, toggle] as const;
}
// Threads with sub-threads start collapsed: a thread lists as expanded only once opened.
const [expandedThreads, toggleExpanded] = persistedSet("tandem.sidebar.expandedThreads");
const [collapsedProjects, toggleProject] = persistedSet("tandem.sidebar.collapsedProjects");

function ThreadRow(props: { env: Environment; t: ThreadSummary; row: ThreadRowModel }) {
  const editing = () => editingThread() === props.t.thread_id;
  const copy = (text: string, what: string) =>
    navigator.clipboard?.writeText(text).then(
      () => toast(`${what} copied.`, "info", 1500),
      () => toast(`Could not copy the ${what.toLowerCase()}.`, "warning"),
    );
  const items = (): MenuItem[] => [
    { label: "Rename", onSelect: () => setEditingThread(props.t.thread_id) },
    { label: props.t.pinned_ms != null ? "Unpin" : "Pin", onSelect: () => void setPinned(props.env, props.t.thread_id, props.t.pinned_ms == null) },
    { label: "Copy thread id", onSelect: () => void copy(props.t.thread_id, "Thread id") },
    {
      label: props.t.archived_ms != null ? "Unarchive" : "Archive",
      onSelect: () => void setArchived(props.env, props.t.thread_id, props.t.archived_ms == null),
    },
  ];
  const expanded = () => expandedThreads().has(props.t.thread_id);
  let hoverTimer: ReturnType<typeof setTimeout> | undefined;
  onCleanup(() => clearTimeout(hoverTimer));
  return (
    <span
      class="thread-row"
      classList={{ "is-child": props.row.depth > 0 }}
      style={{ "--depth": props.row.depth }}
      data-thread={props.t.thread_id}
      onContextMenu={(e) => openContextMenu(e, items())}
      onDblClick={(e) => {
        e.preventDefault();
        setEditingThread(props.t.thread_id);
      }}
    >
      <Show when={props.row.kids > 0} fallback={<span class="thread-twisty-space" aria-hidden="true" />}>
        <button
          type="button"
          class="thread-twisty"
          aria-expanded={expanded()}
          aria-label={`${expanded() ? "Hide" : "Show"} ${props.row.kids} sub-thread${props.row.kids === 1 ? "" : "s"}`}
          title={`${props.row.kids} sub-thread${props.row.kids === 1 ? "" : "s"}`}
          onClick={(e) => {
            e.stopPropagation();
            e.preventDefault();
            toggleExpanded(props.t.thread_id);
          }}
        >
          <Icon name={expanded() ? "chevron-down" : "chevron-right"} size={12} />
        </button>
      </Show>
      <A
        href={threadPath(props.env.id, props.t.thread_id)}
        class="thread-link"
        tabindex="-1"
        // Start loading on hover: by the click, the thread's history is usually here.
        onMouseEnter={() => {
          hoverTimer = setTimeout(() => props.env.state() === "connected" && props.env.prefetch(props.t.thread_id), 60);
        }}
        onMouseLeave={() => clearTimeout(hoverTimer)}
      >
        <Show when={props.t.pinned_ms != null}>
          <span class="pin" aria-label="Pinned" title="Pinned">
            <Icon name="pin" size={12} />
          </span>
        </Show>
        <span class="thread-link-title">
          <EditableTitle
            value={props.t.title || "Untitled"}
            editing={editing()}
            onEdit={(on) => setEditingThread(on ? props.t.thread_id : null)}
            onSave={(t) => void renameThread(props.env, props.t.thread_id, t)}
            label="Thread title"
            class="thread-row-input"
          />
        </span>
        <Show when={props.row.kids > 0 && !expanded()}>
          <span class="thread-kids" title="Sub-threads">{props.row.kids}</span>
        </Show>
        <Show when={props.t.status !== "idle"}>
          <span class={`badge status-${props.t.status}`}>{props.t.status.replaceAll("_", " ")}</span>
        </Show>
      </A>
      <Menu label={`Actions for ${props.t.title || "Untitled"}`} items={items} class="thread-menu" />
    </span>
  );
}

/** A flat, keyboard-navigable list of threads, with sub-threads nested under their parents. */
function ThreadGroup(props: { env: Environment; label: string; threads: ThreadSummary[]; heading?: boolean }) {
  const navigate = useNavigate();
  const params = useParams<{ thread?: string }>();
  const byId = createMemo(() => new Map(props.threads.map((t) => [t.thread_id, t])));
  // Opening a sub-thread expands its ancestors, so it is never hidden (they can be collapsed again).
  createEffect(
    on(
      // The list too: a new fork is opened before its summary arrives.
      () => [params.thread, props.threads.length] as const,
      ([id]) => {
        if (!id) return;
        for (const a of ancestorsOf(id, untrack(() => props.threads))) if (!untrack(expandedThreads).has(a)) toggleExpanded(a, true);
      },
    ),
  );
  const shownCollapsed = createMemo(() => {
    const exp = expandedThreads();
    return new Set(props.threads.map((t) => t.thread_id).filter((id) => !exp.has(id)));
  });
  const rows = createMemo(() => threadTree(props.threads, shownCollapsed()), undefined, {
    equals: (a, b) => a.length === b.length && a.every((x, i) => x.id === b[i]!.id && x.depth === b[i]!.depth && x.kids === b[i]!.kids),
  });
  const ids = createMemo(() => rows().map((r) => r.id), undefined, { equals: (a, b) => a.length === b.length && a.every((x, i) => x === b[i]) });
  const rowOf = createMemo(() => new Map(rows().map((r) => [r.id, r])));
  return (
    <Show when={props.threads.length > 0}>
      <Show when={props.heading !== false}>
        <h3 class="thread-group">{props.label}</h3>
      </Show>
      {/* Keyed by id: a summary update must not remount the row (and close its open menu). */}
      <List
        label={`${props.label} threads on ${props.env.label}`}
        items={ids()}
        key={(id) => id}
        selected={params.thread ?? null}
        onSelect={(id) => navigate(threadPath(props.env.id, id))}
      >
        {(id) => (
          <Show when={byId().get(id) && rowOf().get(id)}>
            <ThreadRow env={props.env} t={byId().get(id)!} row={rowOf().get(id)!} />
          </Show>
        )}
      </List>
    </Show>
  );
}

/** A project's threads under a collapsible header with its own new-thread button and menu. */
function ProjectSection(props: {
  env: Environment;
  group: ProjectGroup;
  onCreate: (projectId: string | null) => void;
  onRenameProject: (p: ProjectInfo) => void;
  onRemoveProject: (p: ProjectInfo) => void;
}) {
  const navigate = useNavigate();
  const key = () => `${props.env.id}:${props.group.key}`;
  const open = () => !collapsedProjects().has(key());
  const defaultsHref = () =>
    `/settings/defaults?env=${encodeURIComponent(props.env.id)}${props.group.project ? `&project=${encodeURIComponent(props.group.project.project_id)}` : ""}`;
  const items = (): MenuItem[] => [
    { label: "New thread", onSelect: () => props.onCreate(props.group.project?.project_id ?? null) },
    { label: "Thread defaults…", onSelect: () => navigate(defaultsHref()) },
    ...(props.group.project
      ? [
          { label: "Rename project…", onSelect: () => props.onRenameProject(props.group.project!) },
          { label: "Remove from tandem…", danger: true, onSelect: () => props.onRemoveProject(props.group.project!) },
        ]
      : []),
  ];
  return (
    <div class="project-section" data-project={props.group.key || "none"}>
      <div class="project-head" onContextMenu={(e) => openContextMenu(e, items())}>
        <button type="button" class="project-toggle" aria-expanded={open()} onClick={() => toggleProject(key())} title={props.group.project?.path}>
          <Icon name={open() ? "chevron-down" : "chevron-right"} size={12} />
          <span class="project-name">{props.group.label}</span>
          <Show when={!open() && props.group.threads.length > 0}>
            <span class="thread-kids">{props.group.threads.length}</span>
          </Show>
        </button>
        <button
          type="button"
          class="icon-link project-add"
          title={`New thread in ${props.group.label}`}
          aria-label={`New thread in ${props.group.label}`}
          onClick={() => props.onCreate(props.group.project?.project_id ?? null)}
        >
          <Icon name="plus" size={12} />
        </button>
        <Menu label={`Actions for ${props.group.label}`} items={items} class="thread-menu" />
      </div>
      <Show when={open()}>
        <ThreadGroup env={props.env} label={props.group.label} threads={props.group.threads} heading={false} />
        <Show when={props.group.threads.length === 0}>
          <p class="muted small project-empty">No threads yet.</p>
        </Show>
      </Show>
    </div>
  );
}

function AddProjectDialog(props: { env: Environment; open: boolean; onClose: () => void }) {
  const [path, setPath] = createSignal("");
  const [name, setName] = createSignal("");
  const save = async () => {
    if (!path().trim()) return;
    try {
      await props.env.call({ type: "project.create", path: path().trim(), name: name().trim() || null });
      setPath("");
      setName("");
      props.onClose();
    } catch (e) {
      toast(`Could not add the project: ${(e as Error).message}`, "warning");
    }
  };
  return (
    <Dialog
      open={props.open}
      title={`Add a project on ${props.env.label}`}
      onClose={props.onClose}
      footer={
        <>
          <Button variant="ghost" onClick={props.onClose}>
            Cancel
          </Button>
          <Button variant="primary" onClick={() => void save()}>
            Add project
          </Button>
        </>
      }
    >
      <form
        onSubmit={(e) => {
          e.preventDefault();
          void save();
        }}
      >
        <Input label={`Folder on ${props.env.label}`} placeholder="/home/me/code/app" value={path()} onInput={(e) => setPath(e.currentTarget.value)} />
        <Input label="Name (optional)" placeholder="Folder name" value={name()} onInput={(e) => setName(e.currentTarget.value)} />
        <p class="muted small">Threads in a project run in that folder. tandem never moves or deletes its files.</p>
      </form>
    </Dialog>
  );
}

function RenameProjectDialog(props: { env: Environment; project: ProjectInfo | null; onClose: () => void }) {
  const [name, setName] = createSignal("");
  const save = async () => {
    const p = props.project;
    if (!p || !name().trim()) return;
    try {
      await props.env.call({ type: "project.rename", project_id: p.project_id, name: name().trim() });
      props.onClose();
    } catch (e) {
      toast(`Could not rename the project: ${(e as Error).message}`, "warning");
    }
  };
  return (
    <Dialog
      open={!!props.project}
      title="Rename project"
      onClose={props.onClose}
      footer={
        <>
          <Button variant="ghost" onClick={props.onClose}>
            Cancel
          </Button>
          <Button variant="primary" onClick={() => void save()}>
            Rename
          </Button>
        </>
      }
    >
      <form
        onSubmit={(e) => {
          e.preventDefault();
          void save();
        }}
      >
        <Input label="Name" value={props.project?.name ?? ""} ref={(el) => queueMicrotask(() => el.select())} onInput={(e) => setName(e.currentTarget.value)} />
      </form>
    </Dialog>
  );
}

function RemoveProjectDialog(props: { env: Environment; project: ProjectInfo | null; onClose: () => void }) {
  const remove = async () => {
    const p = props.project;
    if (!p) return;
    try {
      await props.env.call({ type: "project.delete", project_id: p.project_id });
      props.onClose();
    } catch (e) {
      toast(`Could not remove the project: ${(e as Error).message}`, "warning");
    }
  };
  return (
    <Dialog
      open={!!props.project}
      title={`Remove ${props.project?.name ?? "project"}?`}
      onClose={props.onClose}
      footer={
        <>
          <Button variant="ghost" onClick={props.onClose}>
            Cancel
          </Button>
          <Button variant="danger" onClick={() => void remove()}>
            Remove
          </Button>
        </>
      }
    >
      <p>tandem forgets this project and its threads. The folder and its files stay as they are.</p>
    </Dialog>
  );
}

function EnvironmentThreads(props: { env: Environment }) {
  const navigate = useNavigate();
  const [showArchived, setShowArchived] = createSignal(false);
  const [addingProject, setAddingProject] = createSignal(false);
  const [renamingProject, setRenamingProject] = createSignal<ProjectInfo | null>(null);
  const [removingProject, setRemovingProject] = createSignal<ProjectInfo | null>(null);
  const [archived] = createResource(
    () => (showArchived() && props.env.state() === "connected" ? props.env.threadList().length + 1 : null),
    async () => {
      const ok = await props.env.call({ type: "thread.list", include_archived: true, limit: 200 }, { quiet: true });
      return ok.type === "thread_page" ? ok.threads.filter((t) => t.archived_ms != null) : [];
    },
  );
  const create = async (projectId: string | null) => {
    const id = await createThread(props.env, projectId);
    if (id) navigate(threadPath(props.env.id, id));
  };
  // A pinned thread's sub-threads (subagents, forks) count as pinned too, so they nest under it.
  const pins = createMemo(() => effectivePins(props.env.threadList()));
  const pinned = () => props.env.threadList().filter((t) => pins().has(t.thread_id));
  const groups = createMemo(() =>
    groupByProject(
      props.env.threadList().filter((t) => !pins().has(t.thread_id)),
      props.env.projects(),
    ),
  );
  const newItems = (): MenuItem[] => [
    { label: "New thread (no project)", onSelect: () => void create(null) },
    ...props.env.projects().map((p) => ({ label: `New thread in ${p.name}`, onSelect: () => void create(p.project_id) })),
    { label: "Add project…", onSelect: () => setAddingProject(true) },
    { label: "Thread defaults…", onSelect: () => navigate(`/settings/defaults?env=${encodeURIComponent(props.env.id)}`) },
  ];
  const rtt = () => props.env.rtt();
  // The ssh connect step (desktop) while a connect is under way: an upload can take minutes.
  const connectStep = () => {
    const st = props.env.state();
    const p = progressOf(props.env.id);
    return (st === "connecting" || st === "handshaking") && p ? describeProgress(p) : null;
  };
  return (
    <section class="env" aria-label={props.env.label} data-env={props.env.id} data-state={props.env.state()}>
      <header class="env-header">
        <span class={`dot dot-${props.env.state()}`} title={props.env.lastError() ?? STATE_LABEL[props.env.state()]} />
        <span class="env-label">{props.env.label}</span>
        <span class="env-state" data-testid="env-state">
          {STATE_LABEL[props.env.state()]}
          <Show when={props.env.state() === "connected" && rtt() != null}>
            {" "}
            · {Math.round(rtt()!)} ms
          </Show>
        </span>
        <Show when={props.env.state() === "offline" || props.env.state() === "reconnecting"}>
          <Button
            size="sm"
            variant="ghost"
            onClick={() => {
              props.env.disconnect();
              props.env.connect();
            }}
          >
            Reconnect
          </Button>
        </Show>
        <Menu label="New thread" trigger={<Icon name="plus" size={14} />} items={newItems} />
      </header>
      <Show when={connectStep()}>
        <p class="muted small pad" data-testid="env-progress">
          {connectStep()}
        </p>
      </Show>
      <Show when={props.env.lastError() && props.env.state() !== "connected"}>
        <p class="env-error small">
          {connectStep() ? `Last attempt failed: ${props.env.lastError()}` : props.env.lastError()}
        </p>
      </Show>
      <ThreadGroup env={props.env} label="Pinned" threads={pinned()} />
      <For each={groups()}>
        {(g) => (
          <ProjectSection
            env={props.env}
            group={g}
           
            onCreate={(id) => void create(id)}
            onRenameProject={setRenamingProject}
            onRemoveProject={setRemovingProject}
          />
        )}
      </For>
      <Show when={props.env.threadList().length === 0 && props.env.projects().length === 0}>
        <p class="muted small pad">No threads yet.</p>
      </Show>
      <div class="env-foot">
        <button type="button" class="link-button small" onClick={() => setAddingProject(true)}>
          Add project
        </button>
        <button type="button" class="link-button small" aria-expanded={showArchived()} onClick={() => setShowArchived((v) => !v)}>
          {showArchived() ? "Hide archived" : "Show archived"}
        </button>
      </div>
      <Show when={showArchived()}>
        <ThreadGroup
          env={props.env}
          label="Archived"
          threads={archived() ?? []}
        />
        <Show when={archived() && archived()!.length === 0}>
          <p class="muted small pad">Nothing archived.</p>
        </Show>
      </Show>
      <AddProjectDialog env={props.env} open={addingProject()} onClose={() => setAddingProject(false)} />
      <RenameProjectDialog env={props.env} project={renamingProject()} onClose={() => setRenamingProject(null)} />
      <RemoveProjectDialog env={props.env} project={removingProject()} onClose={() => setRemovingProject(null)} />
    </section>
  );
}

function ThreadsSidebar() {
  const envs = useEnvironments();
  const navigate = useNavigate();
  useShortcut({ key: "n", mod: true, alt: true }, () => {
    const env = envs.list().find((e) => e.state() === "connected");
    if (env) void createThread(env, null).then((id) => id && navigate(threadPath(env.id, id)));
  });
  return (
    <Show when={envs.list().length > 0} fallback={<p class="muted small pad">No environments. Add one from the home screen.</p>}>
      <For each={envs.list()}>{(env) => <EnvironmentThreads env={env} />}</For>
    </Show>
  );
}

export function register(): void {
  registerPanel({ id: "threads", slot: "sidebar", title: "Threads", component: ThreadsSidebar });
}
