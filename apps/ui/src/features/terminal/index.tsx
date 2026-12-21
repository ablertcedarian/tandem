import { type Accessor, createEffect, createSignal, For, on, type Setter, Show } from "solid-js";
import type { ForwardInfo, PtyExitStatus, PtyInfo } from "../../gen/proto";
import { registerPanel, type ThreadContext } from "../../shell/extensions";
import type { Environment } from "../../state/environment";
import { Button, EmptyState, Icon, toast } from "../../ui";
import "./terminal.css";
import { TerminalView } from "./TerminalView";
import { exitText } from "./wire";

/**
 * Terminal drawer (SPEC §8): the thread's daemon PTYs as tabs. Terminals outlive the drawer and
 * the page; reopening attaches to them (screen snapshot, then live output), and any number of
 * clients can view and type into the same one. Listening dev-server ports found in the thread's
 * terminals and agent show as chips that open them (forwarded over ssh first).
 */

/**
 * One tab. The object stays the same for the tab's life (`<For>` keys by identity, and a new
 * object would remount the terminal and drop its channel); title and exit are signals.
 */
interface Tab {
  info: PtyInfo;
  /** Set for terminals this view opened (it already has a channel). */
  channelId?: string;
  title: Accessor<string | null>;
  setTitle: Setter<string | null>;
  exit: Accessor<PtyExitStatus | null>;
  setExit: Setter<PtyExitStatus | null>;
}

/** The few words an exited tab shows; the full sentence is its tooltip. */
function exitLabel(s: PtyExitStatus): string {
  if (s.signal != null) return "killed";
  if (s.code != null && s.code !== 0) return `exit ${s.code}`;
  return "exited";
}

function exitFailed(s: PtyExitStatus | null): boolean {
  return !!s && (s.signal != null || (s.code != null && s.code !== 0));
}

function makeTab(info: PtyInfo, channelId?: string): Tab {
  const [title, setTitle] = createSignal<string | null>(info.title ?? null);
  const [exit, setExit] = createSignal<PtyExitStatus | null>(info.exit ?? null);
  return { info, channelId, title, setTitle, exit, setExit };
}

/**
 * A detected dev-server port. Clicking opens it in the browser: over ssh the shell first
 * forwards the port over the ControlMaster (SPEC §9) and the page opens on the local end; the
 * × closes the forward. Forwards also close when the server stops or the environment
 * disconnects.
 */
function PortChip(props: { env: Environment; port: ForwardInfo }) {
  const [busy, setBusy] = createSignal(false);
  const local = () => props.env.ports.open().get(props.port.port);
  const open = async (e: MouseEvent) => {
    e.preventDefault();
    if (busy()) return;
    setBusy(true);
    try {
      const base = await props.env.ports.reach(props.port.port);
      props.env.ports.openExternal(`${base}/`);
    } catch (err) {
      toast(`Port ${props.port.port}: ${(err as Error).message}`, "warning");
    } finally {
      setBusy(false);
    }
  };
  const title = () =>
    `${props.port.label ?? "server"} (pid ${props.port.pid ?? "?"}) on ${props.port.host}:${props.port.port}` +
    (local() !== undefined ? ` · forwarded to localhost:${local()}` : props.env.ports.forwarded ? " · click to forward and open" : "");
  return (
    <span class="terminal-port-chip" classList={{ forwarded: local() !== undefined }} data-port={props.port.port}>
      <a class="terminal-port" href={`http://localhost:${props.port.port}`} aria-busy={busy()} title={title()} onClick={(e) => void open(e)}>
        <span class="terminal-port-dot" />
        <span class="terminal-port-number">:{props.port.port}</span>
        <Show when={local() !== undefined && local() !== props.port.port}>
          <span class="terminal-port-local"> → :{local()}</span>
        </Show>
        <Show when={props.port.label}>
          <span class="terminal-port-label"> {props.port.label}</span>
        </Show>
      </a>
      <Show when={local() !== undefined}>
        <button
          type="button"
          class="terminal-port-close"
          aria-label={`Stop forwarding port ${props.port.port}`}
          title="Stop forwarding"
          onClick={() => void props.env.ports.release(props.port.port).catch((err: Error) => toast(err.message, "warning"))}
        >
          <Icon name="close" size={10} />
        </button>
      </Show>
    </span>
  );
}

function TerminalDrawer(props: Partial<ThreadContext>) {
  const [tabs, setTabs] = createSignal<Tab[]>([]);
  const [active, setActive] = createSignal<string | null>(null);
  const [loaded, setLoaded] = createSignal(false);
  const env = () => props.env;

  const open = async () => {
    const e = env();
    if (!e || !props.threadId) return;
    try {
      const ok = await e.call({ type: "pty.open", thread_id: props.threadId, cols: 100, rows: 20 });
      if (ok.type !== "pty") return;
      setTabs((ts) => [...ts, makeTab(ok.pty, ok.pty.channel_id)]);
      setActive(ok.pty.pty_id);
    } catch (err) {
      toast(`Could not open a terminal: ${(err as Error).message}`, "warning");
    }
  };

  const close = async (id: string) => {
    setTabs((ts) => ts.filter((t) => t.info.pty_id !== id));
    if (active() === id) setActive(tabs().at(-1)?.info.pty_id ?? null);
    try {
      await env()?.call({ type: "pty.close", pty_id: id }, { quiet: true });
    } catch {
      // already gone
    }
  };

  // The thread's existing terminals; a first visit opens one.
  createEffect(
    on(
      () => (env()?.state() === "connected" ? env() : null),
      async (e) => {
        if (!e || loaded() || !props.threadId) return;
        try {
          const ok = await e.call({ type: "pty.list" }, { quiet: true });
          if (ok.type !== "ptys") return;
          const mine = ok.ptys.filter((p) => p.thread_id === props.threadId);
          setLoaded(true);
          if (mine.length === 0) return void open();
          setTabs(mine.map((info) => makeTab(info)));
          setActive(mine.at(-1)!.pty_id);
        } catch (err) {
          toast(`Could not list the terminals: ${(err as Error).message}`, "warning");
        }
      },
    ),
  );

  const ports = (): ForwardInfo[] => {
    const ids = new Set(tabs().map((t) => t.info.pty_id));
    return (env()?.forwards() ?? []).filter((f) => f.thread_id === props.threadId || (f.pty_id != null && ids.has(f.pty_id)));
  };

  return (
    <div class="terminal-drawer" data-thread={props.threadId}>
      <header class="terminal-tabs">
        <div class="terminal-tablist" role="tablist" aria-label="Terminals">
          <For each={tabs()}>
          {(t, i) => (
            <div
              class="terminal-tab"
              classList={{ active: active() === t.info.pty_id, exited: !!t.exit(), failed: exitFailed(t.exit()) }}
              ref={(el) => createEffect(() => active() === t.info.pty_id && el.scrollIntoView?.({ block: "nearest", inline: "nearest" }))}
            >
              <button
                type="button"
                role="tab"
                aria-selected={active() === t.info.pty_id}
                class="terminal-tab-label"
                title={t.exit() ? exitText(t.exit()!) : t.info.cwd}
                onClick={() => setActive(t.info.pty_id)}
              >
                <span class="terminal-tab-glyph" aria-hidden="true" />
                <span class="terminal-tab-title">{t.title() || `Terminal ${i() + 1}`}</span>
                <Show when={t.exit()}>{(x) => <span class="terminal-exit">{exitLabel(x())}</span>}</Show>
              </button>
              <button type="button" class="terminal-tab-close" aria-label={`Close ${t.title() || `Terminal ${i() + 1}`}`} onClick={() => void close(t.info.pty_id)}>
                <Icon name="close" size={11} />
              </button>
            </div>
          )}
          </For>
        </div>
        <Button size="sm" variant="ghost" class="terminal-new" aria-label="New terminal" title="New terminal" onClick={() => void open()}>
          <Icon name="plus" size={14} />
        </Button>
        <div class="terminal-ports" aria-label="Detected ports">
          <For each={ports()}>{(f) => <PortChip env={env()!} port={f} />}</For>
        </div>
      </header>
      <div class="terminal-body">
        <Show when={tabs().length === 0 && loaded()}>
          <EmptyState compact title="No shells in orbit">
            No terminals. Press + to open one.
          </EmptyState>
        </Show>
        <Show when={env()}>
          {(e) => (
            <For each={tabs()}>
              {(t) => (
                <div class="terminal-pane" classList={{ hidden: active() !== t.info.pty_id }} role="tabpanel">
                  <TerminalView
                    env={e()}
                    ptyId={t.info.pty_id}
                    channelId={t.channelId}
                    active={active() === t.info.pty_id}
                    onExit={(exit) => t.setExit(exit)}
                    onTitle={(title) => t.setTitle(title)}
                  />
                </div>
              )}
            </For>
          )}
        </Show>
      </div>
    </div>
  );
}

export function register(): void {
  registerPanel({ id: "terminal", slot: "thread-bottom", title: "Terminal", component: TerminalDrawer });
}
