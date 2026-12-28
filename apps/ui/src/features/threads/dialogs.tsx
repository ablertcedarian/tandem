import { useLocation, useNavigate } from "@solidjs/router";
import { createEffect, createSignal, on, Show } from "solid-js";
import type { ProjectInfo, ThreadSummary } from "../../gen/proto";
import type { Environment } from "../../state/environment";
import { Button, Dialog, Input, toast } from "../../ui";
import { isWorking, removalSummary } from "./model";

/** Counts deletions, so lists fetched once (the archived threads) know to load again. */
const [deletions, setDeletions] = createSignal(0);
export { deletions };

/** Leaves a thread's page when that thread is being deleted. */
function useLeaveDeleted(env: () => Environment) {
  const location = useLocation();
  const navigate = useNavigate();
  return (ids: ReadonlySet<string>) => {
    const open = /^\/e\/([^/]+)\/t\/([^/]+)/.exec(location.pathname);
    if (open && decodeURIComponent(open[1]!) === env().id && ids.has(open[2]!)) navigate("/", { replace: true });
  };
}

/** Adds a folder on the machine as a project. */
export function AddProjectDialog(props: { env: Environment; open: boolean; onClose: () => void }) {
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
        <Input label={`Folder on ${props.env.label}`} placeholder="~/code/app" value={path()} onInput={(e) => setPath(e.currentTarget.value)} />
        <Input label="Name (optional)" placeholder="Folder name" value={name()} onInput={(e) => setName(e.currentTarget.value)} />
        <p class="muted small">Threads in a project run in that folder. tandem never moves or deletes its files.</p>
      </form>
    </Dialog>
  );
}

export function RenameProjectDialog(props: { env: Environment; project: ProjectInfo | null; onClose: () => void }) {
  const [name, setName] = createSignal("");
  // Starts from the current name each time it opens.
  createEffect(on(() => props.project, (p) => setName(p?.name ?? "")));
  const save = async () => {
    const p = props.project;
    const next = name().trim();
    if (!p || !next) return;
    if (next === p.name) return props.onClose();
    try {
      await props.env.call({ type: "project.rename", project_id: p.project_id, name: next });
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
          <Button variant="primary" disabled={!name().trim()} onClick={() => void save()}>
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
        <Input label="Name" value={name()} ref={(el) => queueMicrotask(() => el.select())} onInput={(e) => setName(e.currentTarget.value)} />
        <p class="muted small">Only the name in tandem changes, not the folder.</p>
      </form>
    </Dialog>
  );
}

export function RemoveProjectDialog(props: { env: Environment; project: ProjectInfo | null; onClose: () => void }) {
  const [busy, setBusy] = createSignal(false);
  const leave = useLeaveDeleted(() => props.env);
  const threads = () => props.env.threadList().filter((t) => t.project_id === props.project?.project_id);
  const working = () => threads().filter(isWorking);
  const remove = async () => {
    const p = props.project;
    if (!p || busy()) return;
    const ids = new Set(threads().map((t) => t.thread_id));
    setBusy(true);
    try {
      await props.env.call({ type: "project.delete", project_id: p.project_id });
      setDeletions((n) => n + 1);
      leave(ids);
      props.onClose();
      toast(`Removed ${p.name}.`, "success");
    } catch (e) {
      toast(`Could not remove the project: ${(e as Error).message}`, "warning");
    } finally {
      setBusy(false);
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
          <Button variant="danger" disabled={busy() || working().length > 0} onClick={() => void remove()}>
            {busy() ? "Removing…" : "Remove"}
          </Button>
        </>
      }
    >
      <p>{removalSummary(threads().length)} This can't be undone.</p>
      <p class="muted small">
        The folder <code>{props.project?.path}</code> and its files stay as they are, and so do any worktrees its threads made.
      </p>
      <Show when={working()[0]}>
        {(t) => (
          <p class="error-text" role="status">
            "{t().title || "Untitled"}" is still working{working().length > 1 ? `, and ${working().length - 1} more` : ""}. Stop it first.
          </p>
        )}
      </Show>
    </Dialog>
  );
}

export function DeleteThreadDialog(props: { env: Environment; thread: ThreadSummary | null; onClose: () => void }) {
  const [busy, setBusy] = createSignal(false);
  const leave = useLeaveDeleted(() => props.env);
  // The live summary: the thread may start or finish a turn while this is open.
  const live = () => props.env.threadList().find((t) => t.thread_id === props.thread?.thread_id) ?? props.thread;
  const working = () => !!live() && isWorking(live()!);
  const kids = () => props.env.threadList().filter((t) => t.parent_thread_id === props.thread?.thread_id).length;
  const remove = async () => {
    const t = props.thread;
    if (!t || busy()) return;
    setBusy(true);
    try {
      await props.env.call({ type: "thread.delete", thread_id: t.thread_id });
      setDeletions((n) => n + 1);
      leave(new Set([t.thread_id]));
      props.onClose();
    } catch (e) {
      toast(`Could not delete the thread: ${(e as Error).message}`, "warning");
    } finally {
      setBusy(false);
    }
  };
  return (
    <Dialog
      open={!!props.thread}
      title="Delete this thread?"
      onClose={props.onClose}
      footer={
        <>
          <Button variant="ghost" onClick={props.onClose}>
            Cancel
          </Button>
          <Button variant="danger" disabled={busy() || working()} onClick={() => void remove()}>
            {busy() ? "Deleting…" : "Delete"}
          </Button>
        </>
      }
    >
      <p>
        "{props.thread?.title || "Untitled"}" is removed from every device. This can't be undone; archive it instead to only hide it.
      </p>
      <Show when={kids() > 0}>
        <p class="muted small">Its {kids() === 1 ? "sub-thread stays" : `${kids()} sub-threads stay`} in the list.</p>
      </Show>
      <Show when={live()?.worktree}>{(w) => <p class="muted small">Its worktree stays at <code>{w().path}</code>.</p>}</Show>
      <Show when={working()}>
        <p class="error-text" role="status">
          It is still working. Stop it first.
        </p>
      </Show>
    </Dialog>
  );
}
