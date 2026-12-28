import type { ProjectInfo, ThreadSummary } from "../../gen/proto";

/** A turn is under way or waiting on the user: the thread cannot be deleted until it stops. */
export function isWorking(t: ThreadSummary): boolean {
  return t.status === "running" || t.status === "waiting_for_approval" || t.status === "waiting_for_input";
}

/** What removing a project with `n` listed threads takes with it. */
export function removalSummary(n: number): string {
  if (n === 0) return "tandem forgets this project, and any archived threads in it.";
  return `tandem forgets this project and deletes its ${n === 1 ? "thread" : `${n} threads`}, plus any archived ones.`;
}

/** One sidebar row: a thread, how deep it nests under its parent, and how many sub-threads it has. */
export interface ThreadRowModel {
  id: string;
  depth: number;
  kids: number;
}

export interface ProjectGroup {
  /** Project id, or "" for threads without a project. */
  key: string;
  label: string;
  project: ProjectInfo | null;
  threads: ThreadSummary[];
}

/**
 * Splits unpinned threads by project: one group per known project (in the projects' order,
 * empty ones included so a new project shows up at once), then "No project" for scratch
 * threads and threads whose project this client does not know.
 */
export function groupByProject(threads: ThreadSummary[], projects: ProjectInfo[]): ProjectGroup[] {
  const known = new Set(projects.map((p) => p.project_id));
  const groups: ProjectGroup[] = projects.map((p) => ({
    key: p.project_id,
    label: p.name,
    project: p,
    threads: threads.filter((t) => t.project_id === p.project_id),
  }));
  const loose = threads.filter((t) => !t.project_id || !known.has(t.project_id));
  if (loose.length > 0) groups.push({ key: "", label: "No project", project: null, threads: loose });
  return groups;
}

/**
 * Orders threads as a tree: each sub-thread (fork, delegated task) right under its parent,
 * indented by depth. A thread whose parent is not in `threads` is a root. Children of a thread
 * in `collapsed` are left out (its `kids` still counts them). Roots and siblings keep the
 * input order.
 */
export function threadTree(threads: ThreadSummary[], collapsed: ReadonlySet<string>): ThreadRowModel[] {
  const ids = new Set(threads.map((t) => t.thread_id));
  const children = new Map<string, ThreadSummary[]>();
  const roots: ThreadSummary[] = [];
  for (const t of threads) {
    const parent = t.parent_thread_id;
    if (parent && parent !== t.thread_id && ids.has(parent)) {
      const list = children.get(parent) ?? [];
      list.push(t);
      children.set(parent, list);
    } else roots.push(t);
  }
  const out: ThreadRowModel[] = [];
  const seen = new Set<string>();
  const walk = (t: ThreadSummary, depth: number) => {
    if (seen.has(t.thread_id)) return;
    seen.add(t.thread_id);
    const kids = children.get(t.thread_id) ?? [];
    out.push({ id: t.thread_id, depth, kids: kids.length });
    if (!collapsed.has(t.thread_id)) for (const k of kids) walk(k, depth + 1);
  };
  for (const r of roots) walk(r, 0);
  // A parent cycle has no root; show those threads flat rather than losing them.
  for (const t of threads) if (!seen.has(t.thread_id) && !isHiddenChild(t, collapsed, threads)) walk(t, 0);
  return out;
}

function isHiddenChild(t: ThreadSummary, collapsed: ReadonlySet<string>, threads: ThreadSummary[]): boolean {
  const byId = new Map(threads.map((x) => [x.thread_id, x]));
  let p = t.parent_thread_id;
  const guard = new Set<string>();
  while (p && byId.has(p) && !guard.has(p)) {
    if (collapsed.has(p)) return true;
    guard.add(p);
    p = byId.get(p)!.parent_thread_id;
  }
  return false;
}

/** The ancestors of `id` within `threads`, nearest first (to expand them when it is selected). */
export function ancestorsOf(id: string, threads: ThreadSummary[]): string[] {
  const byId = new Map(threads.map((x) => [x.thread_id, x]));
  const out: string[] = [];
  let p = byId.get(id)?.parent_thread_id;
  while (p && byId.has(p) && !out.includes(p)) {
    out.push(p);
    p = byId.get(p)!.parent_thread_id;
  }
  return out;
}
