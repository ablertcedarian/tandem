import { useNavigate } from "@solidjs/router";
import { createEffect, createSignal, For, on, onCleanup, Show } from "solid-js";
import type { SearchHit } from "../../gen/proto";
import { createThread } from "../../shell/actions";
import { threadPath, useEnvironments } from "../../shell/context";
import { registerPanel } from "../../shell/extensions";
import { setTheme, theme } from "../../shell/theme";
import { Dialog, Kbd, useShortcut } from "../../ui";
import { rank } from "./model";

export { matchScore, rank } from "./model";

interface Entry {
  key: string;
  group: "Commands" | "Threads" | "Messages";
  label: string;
  detail?: string;
  run: () => void;
}

const SEARCH_DEBOUNCE_MS = 150;

/** Mod+K: commands, thread titles, and the daemon's full-text thread search (R6 §3.19). */
function Palette() {
  const envs = useEnvironments();
  const navigate = useNavigate();
  const [open, setOpen] = createSignal(false);
  const [query, setQuery] = createSignal("");
  const [active, setActive] = createSignal(0);
  const [hits, setHits] = createSignal<{ envId: string; hit: SearchHit }[]>([]);
  let input!: HTMLInputElement;

  useShortcut({ key: "k", mod: true }, () => {
    setOpen((o) => !o);
    setQuery("");
    setHits([]);
    setActive(0);
    queueMicrotask(() => input?.focus());
  });

  const close = () => setOpen(false);
  const go = (fn: () => void) => () => {
    close();
    fn();
  };

  const commands = (): Entry[] => {
    const env = envs.list().find((e) => e.state() === "connected");
    const list: Entry[] = [];
    if (env) list.push({ key: "cmd:new", group: "Commands", label: "New thread (no folder)", detail: env.label, run: go(() => void createThread(env, null).then((id) => id && navigate(threadPath(env.id, id)))) });
    list.push(
      { key: "cmd:settings", group: "Commands", label: "Open settings", run: go(() => navigate("/settings")) },
      { key: "cmd:diagnostics", group: "Commands", label: "Open diagnostics", run: go(() => navigate("/diagnostics")) },
      { key: "cmd:theme", group: "Commands", label: theme() === "dark" ? "Switch to light theme" : "Switch to dark theme", run: go(() => setTheme(theme() === "dark" ? "light" : "dark")) },
      { key: "cmd:home", group: "Commands", label: "Go home", run: go(() => navigate("/")) },
    );
    return list;
  };

  const entries = (): Entry[] => {
    const q = query();
    const cmds = rank(commands(), (c) => c.label, q, 6);
    const threads = envs.list().flatMap((env) => env.allThreads().map((t) => ({ env, t })));
    const titled = rank(threads, (x) => x.t.title || "Untitled", q, 12).map(
      ({ env, t }): Entry => ({
        key: `t:${env.id}:${t.thread_id}`,
        group: "Threads",
        label: t.title || "Untitled",
        detail: `${env.label}${t.archived_ms != null ? " · archived" : ""}`,
        run: go(() => navigate(threadPath(env.id, t.thread_id))),
      }),
    );
    const seen = new Set(titled.map((e) => e.key));
    const messages = hits()
      .filter(({ envId, hit }) => hit.item_id || !seen.has(`t:${envId}:${hit.thread_id}`))
      .map(
        ({ envId, hit }): Entry => ({
          key: `h:${envId}:${hit.thread_id}:${hit.item_id ?? ""}`,
          group: "Messages",
          label: hit.snippet || hit.title,
          detail: hit.title,
          run: go(() => navigate(threadPath(envId, hit.thread_id))),
        }),
      );
    return [...cmds, ...titled, ...messages];
  };

  // Debounced server search across every connected environment; stale replies are dropped.
  let timer: ReturnType<typeof setTimeout> | undefined;
  let generation = 0;
  createEffect(
    on(query, (q) => {
      clearTimeout(timer);
      setActive(0);
      const gen = ++generation;
      if (q.trim().length < 2) {
        setHits([]);
        return;
      }
      timer = setTimeout(() => {
        const connected = envs.list().filter((e) => e.state() === "connected");
        void Promise.all(
          connected.map((env) =>
            env
              .call({ type: "thread.search", query: q.trim(), limit: 20 }, { quiet: true })
              .then((ok) => (ok.type === "search_results" ? ok.hits.map((hit) => ({ envId: env.id, hit })) : []))
              .catch(() => []),
          ),
        ).then((all) => gen === generation && setHits(all.flat()));
      }, SEARCH_DEBOUNCE_MS);
    }),
  );
  onCleanup(() => clearTimeout(timer));

  const onKeyDown = (e: KeyboardEvent) => {
    const list = entries();
    if (e.key === "ArrowDown" || e.key === "ArrowUp") {
      e.preventDefault();
      if (list.length) setActive((i) => (i + (e.key === "ArrowDown" ? 1 : list.length - 1)) % list.length);
    } else if (e.key === "Enter") {
      e.preventDefault();
      list[active()]?.run();
    }
  };

  return (
    <Dialog open={open()} onClose={close} title="Go to…">
      <div class="palette">
        <input
          ref={input}
          class="input palette-input"
          role="combobox"
          aria-expanded="true"
          aria-controls="palette-results"
          aria-label="Search threads and commands"
          placeholder="Search threads, messages and commands"
          value={query()}
          onInput={(e) => setQuery(e.currentTarget.value)}
          onKeyDown={onKeyDown}
        />
        <ul id="palette-results" class="palette-results" role="listbox" aria-label="Results">
          <For each={entries()}>
            {(e, i) => (
              <>
                <Show when={i() === 0 || entries()[i() - 1]!.group !== e.group}>
                  <li class="palette-group" role="presentation">
                    {e.group}
                  </li>
                </Show>
                <li
                  role="option"
                  class="palette-item"
                  aria-selected={i() === active()}
                  data-key={e.key}
                  onMouseEnter={() => setActive(i())}
                  onClick={() => e.run()}
                >
                  <span class="palette-label">{e.label}</span>
                  <Show when={e.detail}>
                    <span class="muted small">{e.detail}</span>
                  </Show>
                </li>
              </>
            )}
          </For>
          <Show when={entries().length === 0}>
            <li class="muted pad">No matches.</li>
          </Show>
        </ul>
        <p class="muted small">
          <Kbd keys={["↑", "↓"]} /> move · <Kbd keys={["Enter"]} /> open · <Kbd keys={["Esc"]} /> close
        </p>
      </div>
    </Dialog>
  );
}

export function register(): void {
  registerPanel({ id: "palette", slot: "sidebar", title: "Palette", order: 0, component: Palette });
}
