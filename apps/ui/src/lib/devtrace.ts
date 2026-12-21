/** Dev-only tracing of what the app does (timings, sizes, errors), sent to the vite server. */
const on = import.meta.env.DEV;
let buf: string[] = [];
let timer: ReturnType<typeof setTimeout> | null = null;
const t0 = Date.now();

export function trace(kind: string, data: Record<string, unknown> = {}): void {
  if (!on) return;
  buf.push(JSON.stringify({ t: Date.now() - t0, at: new Date().toISOString().slice(11, 23), kind, ...data }));
  if (timer === null)
    timer = setTimeout(() => {
      const body = buf.join("\n");
      buf = [];
      timer = null;
      void fetch("/__devlog", { method: "POST", body }).catch(() => {});
    }, 500);
}

if (on && typeof window !== "undefined") {
  trace("boot", { url: location.href, ua: navigator.userAgent.slice(0, 60) });
  window.addEventListener("error", (e) => trace("error", { msg: String(e.message), src: e.filename, line: e.lineno }));
  window.addEventListener("unhandledrejection", (e) => trace("rejection", { msg: String((e.reason as Error)?.message ?? e.reason) }));
  const push = history.pushState.bind(history);
  history.pushState = (...a: Parameters<History["pushState"]>) => {
    push(...a);
    trace("nav", { to: location.pathname });
  };
  document.addEventListener("click", (e) => {
    const el = (e.target as Element | null)?.closest?.("a,button");
    if (el) trace("click", { tag: el.tagName, text: (el.textContent ?? "").trim().slice(0, 40), href: el.getAttribute("href"), cls: el.className?.toString().slice(0, 40) });
  }, true);
}
