import { type Accessor, createSignal } from "solid-js";

/**
 * How this client reaches a port on the daemon's machine (SPEC §9 port forwards): a dev server
 * the daemon detected, or the MCP gateway's OAuth loopback redirect (SPEC §7).
 *
 * - Over ssh the daemon's `127.0.0.1` is another machine's: the desktop shell forwards the port
 *   over the ssh ControlMaster (`ssh -O forward`), and the browser opens the local end.
 * - The Mac's own daemon and a dev WebSocket daemon are reached directly.
 */
export interface PortAccess {
  /** True when ports need a forward first (ssh environments). */
  readonly forwarded: boolean;
  /** Open forwards: remote port → local port. */
  readonly open: Accessor<ReadonlyMap<number, number>>;
  /**
   * The base URL (`http://host:port`) where this machine's browser reaches `remotePort`,
   * forwarding it first when needed. `samePort` insists on the same local port number (an
   * OAuth `redirect_uri` names it); it fails when that port is taken here.
   */
  reach(remotePort: number, opts?: { samePort?: boolean }): Promise<string>;
  /** Drops the forward of `remotePort` (chip dismissed, sign-in done). */
  release(remotePort: number): Promise<void>;
  /** Drops forwards of dev-server ports the daemon no longer reports (pinned ones stay). */
  sync(detected: readonly number[]): void;
  /** Opens a web page in the user's browser. */
  openExternal(url: string): void;
  /**
   * Forgets every forward (the connection closed: a dropped network takes the ssh master and
   * its forwards along, and a disconnect closes them). The next `reach` asks the shell again.
   */
  reset(): void;
}

/** Ports reachable as they are at `host` (the Mac's local daemon, a dev WebSocket daemon). */
export function directPorts(host: string, openExternal: (url: string) => void = browserOpen): PortAccess {
  const [open] = createSignal<ReadonlyMap<number, number>>(new Map());
  const h = host.includes(":") && !host.startsWith("[") ? `[${host}]` : host;
  return {
    forwarded: false,
    open,
    reach: (port) => Promise.resolve(`http://${h}:${port}`),
    release: () => Promise.resolve(),
    sync: () => {},
    openExternal,
    reset: () => {},
  };
}

/** What the ssh variant needs from the desktop shell (`apps/desktop/src-tauri` commands). */
export interface ForwardBackend {
  open(remotePort: number, local: "same" | "prefer"): Promise<number>;
  close(remotePort: number): Promise<void>;
  openExternal(url: string): void;
}

/** Ports of an ssh environment, forwarded over its ControlMaster on demand. */
export function forwardedPorts(backend: ForwardBackend): PortAccess {
  const [open, setOpen] = createSignal<ReadonlyMap<number, number>>(new Map());
  // OAuth redirects are held until their sign-in ends, whatever the port scan says.
  const pinned = new Set<number>();
  // Keyed by port and mode: a `samePort` reach must not join a `prefer` request.
  const inflight = new Map<string, Promise<number>>();
  const drop = (port: number) =>
    setOpen((m) => {
      const n = new Map(m);
      n.delete(port);
      return n;
    });
  // Ports the shell may still hold a forward for; kept across `reset` (a link that dropped
  // while the master lived keeps its forwards), so a later release still closes them.
  const held = new Set<number>();
  const release = async (port: number) => {
    pinned.delete(port);
    drop(port);
    if (!held.delete(port)) return;
    await backend.close(port);
  };
  return {
    forwarded: true,
    open,
    async reach(port, opts) {
      if (opts?.samePort) pinned.add(port);
      // Always asks the shell: its forward registry is idempotent and checks that a held
      // forward still answers, so a forward that died with the connection is opened again.
      const mode = opts?.samePort ? "same" : "prefer";
      const key = `${port}:${mode}`;
      let p = inflight.get(key);
      if (!p) {
        p = backend.open(port, mode).finally(() => inflight.delete(key));
        inflight.set(key, p);
      }
      try {
        const local = await p;
        held.add(port);
        if (opts?.samePort && local !== port) throw new Error(`local port ${port} is in use on this machine`);
        setOpen((m) => new Map(m).set(port, local));
        return `http://localhost:${local}`;
      } catch (e) {
        pinned.delete(port);
        throw e;
      }
    },
    release,
    sync(detected) {
      const live = new Set(detected);
      for (const port of open().keys()) if (!live.has(port) && !pinned.has(port)) void release(port).catch(() => {});
    },
    openExternal: (url) => backend.openExternal(url),
    reset() {
      pinned.clear();
      inflight.clear();
      setOpen(new Map());
    },
  };
}

function browserOpen(url: string): void {
  window.open(url, "_blank", "noopener,noreferrer");
}

/** The port in an OAuth authorization URL's loopback `redirect_uri`, if it has one. */
export function loopbackRedirectPort(authUrl: string | null | undefined): number | null {
  if (!authUrl) return null;
  try {
    const redirect = new URL(authUrl).searchParams.get("redirect_uri");
    if (!redirect) return null;
    const r = new URL(redirect);
    if (r.protocol !== "http:" || !["127.0.0.1", "localhost", "[::1]"].includes(r.hostname)) return null;
    const port = Number(r.port);
    return Number.isInteger(port) && port > 0 && port < 65536 ? port : null;
  } catch {
    return null;
  }
}
