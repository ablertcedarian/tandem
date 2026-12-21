import { FitAddon } from "@xterm/addon-fit";
import { WebglAddon } from "@xterm/addon-webgl";
import { type ITheme, Terminal } from "@xterm/xterm";
import "@xterm/xterm/css/xterm.css";
import { createEffect, on, onCleanup, onMount } from "solid-js";
import type { PtyExitStatus } from "../../gen/proto";
import type { ChannelHandle } from "../../protocol/client";
import type { Environment } from "../../state/environment";
import { decodePty, encodeInput, exitText } from "./wire";

/**
 * One daemon PTY in xterm.js with the WebGL renderer (SPEC §8; DOM renderer when WebGL is
 * unavailable). The daemon owns the process and its screen: attaching paints the snapshot it
 * sends, live bytes follow, and the render window is the channel's credit, returned only after
 * xterm has parsed each chunk, so a busy terminal slows the daemon's sends instead of growing
 * this page's memory.
 */

export interface TerminalHandle {
  /** The buffer as text (tests, terminal excerpts). */
  text(): string;
  renderer: "webgl" | "dom";
  focus(): void;
  /** Messages received from the daemon by kind, and bytes written to the PTY. */
  stats: { output: number; snapshot: number; resize: number; exit: number; sent: number };
}

declare global {
  interface Window {
    __tandemTerminals?: Record<string, TerminalHandle>;
  }
}

function cssVar(name: string, fallback: string): string {
  const v = getComputedStyle(document.documentElement).getPropertyValue(name).trim();
  return v || fallback;
}

const ANSI = ["black", "red", "green", "yellow", "blue", "magenta", "cyan", "white"] as const;

/** The xterm palette, from the `--term-*` variables in terminal.css (paper by day, night sky by dark). */
function theme(): ITheme {
  const t: ITheme = {
    background: cssVar("--term-bg", "#101720"),
    foreground: cssVar("--term-fg", "#f1f3e4"),
    cursor: cssVar("--term-cursor", "#aeb8f2"),
    cursorAccent: cssVar("--term-bg", "#101720"),
    selectionBackground: cssVar("--term-selection", "#2b3554"),
    selectionInactiveBackground: cssVar("--term-selection-inactive", "#223041"),
  };
  for (const name of ANSI) {
    const bright = `bright${name[0]!.toUpperCase()}${name.slice(1)}` as `bright${Capitalize<typeof name>}`;
    const base = cssVar(`--term-${name}`, "");
    const hi = cssVar(`--term-bright-${name}`, "");
    if (base) t[name] = base;
    if (hi) t[bright] = hi;
  }
  return t;
}

/** Calls `fn` when the colour scheme changes: the system's, or the theme picked in settings. */
function onSchemeChange(fn: () => void): () => void {
  const mq = window.matchMedia?.("(prefers-color-scheme: dark)");
  mq?.addEventListener("change", fn);
  const mo = new MutationObserver(fn);
  mo.observe(document.documentElement, { attributes: true, attributeFilter: ["data-theme"] });
  return () => {
    mq?.removeEventListener("change", fn);
    mo.disconnect();
  };
}

export function TerminalView(props: {
  env: Environment;
  ptyId: string;
  /** Channel from `pty.open` (the opener's view); otherwise the view attaches. */
  channelId?: string;
  active: boolean;
  onExit?: (status: PtyExitStatus) => void;
  onTitle?: (title: string) => void;
}) {
  let host!: HTMLDivElement;
  let term: Terminal | undefined;
  let fit: FitAddon | undefined;
  let handle: ChannelHandle | null = null;
  let exited = false;
  let disposed = false;
  let attaching = false;
  let resizeTimer: ReturnType<typeof setTimeout> | undefined;
  let renderer: "webgl" | "dom" = "dom";
  const stats = { output: 0, snapshot: 0, resize: 0, exit: 0, sent: 0 };

  const bind = (label: string) => {
    handle?.close();
    handle = props.env.channel(label, {
      data: (bytes) => receive(bytes),
      closed: () => {
        handle = null;
        // The PTY lives on in the daemon; a lost connection re-attaches when it comes back.
        if (!exited && !disposed && props.env.state() === "connected") void attach();
      },
    });
  };

  const attach = async () => {
    if (attaching || disposed || exited) return;
    attaching = true;
    try {
      const ok = await props.env.call({ type: "pty.attach", pty_id: props.ptyId }, { quiet: true });
      if (ok.type === "pty" && !disposed) {
        if (ok.pty.exit) markExited(ok.pty.exit);
        bind(ok.pty.channel_id);
      }
    } catch (e) {
      term?.write(`\r\n\x1b[2m[could not attach: ${(e as Error).message}]\x1b[0m\r\n`);
    } finally {
      attaching = false;
    }
  };

  const markExited = (status: PtyExitStatus) => {
    if (exited) return;
    exited = true;
    props.onExit?.(status);
  };

  const receive = (bytes: Uint8Array) => {
    const t = term;
    if (!t) return;
    const ack = () => handle?.ack(bytes.length);
    let msg;
    try {
      msg = decodePty(bytes);
    } catch {
      ack();
      return;
    }
    stats[msg.type]++;
    switch (msg.type) {
      case "output":
        t.write(msg.data, ack);
        return;
      case "snapshot":
        t.reset();
        if (t.cols !== msg.cols || t.rows !== msg.rows) t.resize(msg.cols, msg.rows);
        t.write(msg.vt, () => {
          ack();
          // Ours is the newest view: size the PTY to this pane.
          if (props.active) refit();
        });
        return;
      case "resize":
        if (t.cols !== msg.cols || t.rows !== msg.rows) t.resize(msg.cols, msg.rows);
        ack();
        return;
      case "exit":
        ack();
        markExited(msg.status);
        t.write(`\r\n\x1b[2m[process ${exitText(msg.status)}]\x1b[0m\r\n`);
        return;
    }
  };

  const sendResize = () => {
    const t = term;
    if (!t || exited) return;
    clearTimeout(resizeTimer);
    resizeTimer = setTimeout(() => {
      void props.env.call({ type: "pty.resize", pty_id: props.ptyId, cols: t.cols, rows: t.rows }, { quiet: true }).catch(() => {});
    }, 120);
  };

  const refit = () => {
    if (!term || !fit || host.clientWidth === 0 || host.clientHeight === 0) return;
    const before = `${term.cols}x${term.rows}`;
    fit.fit();
    if (`${term.cols}x${term.rows}` !== before) sendResize();
  };

  onMount(() => {
    const t = new Terminal({
      fontFamily: cssVar("--font-mono", "monospace"),
      fontSize: 12.5,
      cursorBlink: true,
      scrollback: 5000,
      theme: theme(),
      allowProposedApi: false,
    });
    term = t;
    fit = new FitAddon();
    t.loadAddon(fit);
    t.open(host);
    try {
      const gl = new WebglAddon();
      gl.onContextLoss(() => {
        gl.dispose();
        renderer = "dom";
      });
      t.loadAddon(gl);
      renderer = "webgl";
    } catch {
      renderer = "dom";
    }
    const input = (bytes: Uint8Array) => {
      if (!handle) return;
      stats.sent += bytes.length - 1;
      handle.send(bytes);
    };
    t.onData((d) => input(encodeInput(d)));
    t.onBinary((d) => input(encodeInput(Uint8Array.from(d, (c) => c.charCodeAt(0) & 0xff))));
    t.onTitleChange((title) => props.onTitle?.(title));
    // tmux keeps its prefix: Ctrl+B and friends go to the terminal, not to app shortcuts.
    t.attachCustomKeyEventHandler(() => true);
    host.addEventListener("keydown", (e) => e.stopPropagation());
    const ro = new ResizeObserver(() => refit());
    ro.observe(host);
    onCleanup(() => ro.disconnect());
    onCleanup(onSchemeChange(() => (t.options.theme = theme())));
    refit();
    if (props.channelId) bind(props.channelId);
    else void attach();
    (window.__tandemTerminals ??= {})[props.ptyId] = {
      text: () => {
        const buf = t.buffer.active;
        const out: string[] = [];
        for (let i = 0; i < buf.length; i++) out.push(buf.getLine(i)?.translateToString(true) ?? "");
        return out.join("\n");
      },
      get renderer() {
        return renderer;
      },
      focus: () => t.focus(),
      stats,
    };
  });

  // Back from a dropped connection: the old channel died with it.
  createEffect(
    on(
      () => props.env.state(),
      (s) => {
        if (s === "connected" && !handle && !exited) void attach();
      },
      { defer: true },
    ),
  );
  createEffect(
    on(
      () => props.active,
      (a) => {
        if (a) {
          queueMicrotask(() => {
            refit();
            term?.focus();
          });
        }
      },
    ),
  );

  onCleanup(() => {
    disposed = true;
    clearTimeout(resizeTimer);
    handle?.close();
    handle = null;
    term?.dispose();
    if (window.__tandemTerminals) delete window.__tandemTerminals[props.ptyId];
  });

  return <div class="terminal-host" ref={host} data-pty={props.ptyId} />;
}
