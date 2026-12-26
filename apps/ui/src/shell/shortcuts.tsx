import { useLocation, useNavigate } from "@solidjs/router";
import { sidebarCollapsed, toggleSidebar } from "./sidebar-width";
import { createSignal, For, type JSX } from "solid-js";
import { Dialog, Kbd, useShortcut } from "../ui";
import { createThread } from "./actions";
import { threadPath, useEnvironments } from "./context";

/**
 * Window-wide shortcuts, borrowed from the Claude desktop app's menu so muscle memory carries
 * over: ⌘N new session, ⌘B sidebar, ⌘W close, ⌘⇧T reopen, ⌘/ shortcut list, ⌘K palette,
 * ⌘, settings. The terminal toggle (⌘` or ⌃`) lives with the thread view.
 */
export const SHORTCUTS: readonly { keys: string[]; label: string }[] = [
  { keys: ["Mod", "N"], label: "New thread (same project)" },
  { keys: ["Mod", "Alt", "N"], label: "New thread (no folder)" },
  { keys: ["Mod", "K"], label: "Search and commands" },
  { keys: ["Mod", "Shift", "B"], label: "Switch between side chat and thread" },
  { keys: ["Mod", "`"], label: "Toggle terminal" },
  { keys: ["Mod", "B"], label: "Toggle sidebar" },
  { keys: ["Mod", "W"], label: "Close thread" },
  { keys: ["Mod", "Shift", "T"], label: "Reopen closed thread" },
  { keys: ["Mod", "Shift", "M"], label: "Model" },
  { keys: ["Mod", "Shift", "E"], label: "Effort" },
  { keys: ["Mod", ","], label: "Settings" },
  { keys: ["Mod", "/"], label: "Keyboard shortcuts" },
];

/** `/e/<env>/t/<thread>` → its parts. */
export function threadRoute(pathname: string): { env: string; thread: string } | null {
  const m = /^\/e\/([^/]+)\/t\/([^/]+)/.exec(pathname);
  return m ? { env: decodeURIComponent(m[1]!), thread: decodeURIComponent(m[2]!) } : null;
}

export function useAppShortcuts(): { sidebarHidden: () => boolean; dialog: () => JSX.Element } {
  const envs = useEnvironments();
  const navigate = useNavigate();
  const location = useLocation();
  const [helpOpen, setHelpOpen] = createSignal(false);
  const closed: string[] = [];

  useShortcut({ key: "n", mod: true, alt: false }, () => {
    const here = threadRoute(location.pathname);
    const env = (here && envs.get(here.env)) || envs.list().find((e) => e.state() === "connected");
    if (!env) return;
    const project = here?.env === env.id ? (env.thread(here.thread).summary()?.project_id ?? null) : null;
    void createThread(env, project).then((id) => id && navigate(threadPath(env.id, id)));
  });
  useShortcut({ key: "b", mod: true }, toggleSidebar);
  useShortcut({ key: "w", mod: true }, () => {
    if (!threadRoute(location.pathname)) return;
    closed.push(location.pathname);
    navigate("/");
  });
  useShortcut({ key: "t", mod: true, shift: true }, () => {
    const last = closed.pop();
    if (last) navigate(last);
  });
  useShortcut({ key: "/", mod: true }, () => setHelpOpen((o) => !o));

  const dialog = () => (
    <Dialog open={helpOpen()} onClose={() => setHelpOpen(false)} title="Keyboard shortcuts">
      <ul class="plain-list shortcut-list">
        <For each={SHORTCUTS}>
          {(s) => (
            <li class="row">
              <span>{s.label}</span>
              <Kbd keys={s.keys} />
            </li>
          )}
        </For>
      </ul>
    </Dialog>
  );
  return { sidebarHidden: sidebarCollapsed, dialog };
}
