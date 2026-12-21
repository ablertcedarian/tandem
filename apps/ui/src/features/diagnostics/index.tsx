import { createResource, createSignal, For, onCleanup, Show } from "solid-js";
import type { DiagnosticsReport } from "../../gen/proto";
import { useEnvironments } from "../../shell/context";
import { registerRoute } from "../../shell/extensions";
import { clearClientLog, clientLog } from "../../state/clientlog";
import type { Environment } from "../../state/environment";
import { Button, Icon, toast } from "../../ui";

export const REFRESH_MS = 5000;

export function formatUptime(ms: number): string {
  const s = Math.floor(ms / 1000);
  const d = Math.floor(s / 86400);
  const h = Math.floor((s % 86400) / 3600);
  const m = Math.floor((s % 3600) / 60);
  if (d > 0) return `${d}d ${h}h`;
  if (h > 0) return `${h}h ${m}m`;
  if (m > 0) return `${m}m ${s % 60}s`;
  return `${s}s`;
}

function EnvDiagnostics(props: { env: Environment }) {
  const [tick, setTick] = createSignal(0);
  const [live, setLive] = createSignal(true);
  const timer = setInterval(() => live() && setTick((t) => t + 1), REFRESH_MS);
  onCleanup(() => clearInterval(timer));
  const [report] = createResource(
    () => (props.env.state() === "connected" ? tick() + 1 : null),
    async (): Promise<DiagnosticsReport | null> => {
      const r = await props.env.call({ type: "diagnostics" }, { quiet: true });
      return r.type === "diagnostics" ? r.report : null;
    },
  );
  const w = () => props.env.welcome();
  const copy = () => {
    const text = JSON.stringify({ env: props.env.label, state: props.env.state(), rtt_ms: props.env.rtt(), welcome: w(), report: report() ?? null, client_errors: clientLog() }, null, 2);
    void navigator.clipboard?.writeText(text).then(
      () => toast("Diagnostics copied", "success", 1500),
      () => toast("Clipboard unavailable", "warning"),
    );
  };
  return (
    <section class="card diag" aria-label={`Diagnostics for ${props.env.label}`} data-env={props.env.id}>
      <header class="row">
        <span class={`dot dot-${props.env.state()}`} />
        <h2 class="card-title">{props.env.label}</h2>
        <span class="spacer" />
        <label class="checkbox small">
          <input type="checkbox" checked={live()} onChange={(e) => setLive(e.currentTarget.checked)} /> Live
        </label>
        <Button size="sm" variant="ghost" onClick={() => setTick((t) => t + 1)}>
          Refresh
        </Button>
        <Button size="sm" variant="ghost" onClick={copy}>
          Copy report
        </Button>
      </header>
      <dl class="kv">
        <dt>Connection</dt>
        <dd data-testid="diag-state">{props.env.state()}</dd>
        <dt>Round trip</dt>
        <dd>{props.env.rtt() != null ? `${Math.round(props.env.rtt()!)} ms` : "—"}</dd>
        <Show when={props.env.lastError()}>
          <dt>Last error</dt>
          <dd class="error-text">{props.env.lastError()}</dd>
        </Show>
        <Show when={w()}>
          <dt>Daemon</dt>
          <dd>
            {w()!.daemon_version} · protocol {w()!.proto}
          </dd>
          <dt>Daemon id</dt>
          <dd>
            <code>{w()!.daemon_id}</code>
          </dd>
          <dt>Capabilities</dt>
          <dd>{w()!.caps.join(", ") || "—"}</dd>
        </Show>
        <Show when={report()}>
          {(r) => (
            <>
              <dt>Uptime</dt>
              <dd data-testid="diag-uptime">{formatUptime(r().uptime_ms)}</dd>
              <dt>Loaded threads</dt>
              <dd>{r().loaded_threads}</dd>
              <dt>Connections</dt>
              <dd>{r().connections}</dd>
            </>
          )}
        </Show>
      </dl>
      <Show when={report()}>
        {(r) => (
          <>
            <h3>Checks</h3>
            <ul class="checks" aria-label="Checks">
              <For each={r().checks ?? []} fallback={<li class="muted">No checks.</li>}>
                {(c) => (
                  <li class={c.ok ? "check-ok" : "check-fail"}>
                    <span aria-label={c.ok ? "passed" : "failed"}><Icon name={c.ok ? "check" : "close"} size={13} /></span> <strong>{c.name}</strong> <span class="muted">{c.detail}</span>
                  </li>
                )}
              </For>
            </ul>
            <h3>Counters</h3>
            <table class="counters">
              <tbody>
                <For each={Object.entries(r().counters ?? {})}>
                  {([k, v]) => (
                    <tr>
                      <th scope="row">
                        <code>{k}</code>
                      </th>
                      <td>{v}</td>
                    </tr>
                  )}
                </For>
              </tbody>
            </table>
            <h3>Daemon log (warnings and errors)</h3>
            <pre class="log-tail" data-testid="daemon-log">{(r().log_tail ?? []).join("\n") || "Nothing logged."}</pre>
          </>
        )}
      </Show>
      <Show when={report.error}>
        <p class="error-text">Diagnostics failed: {(report.error as Error).message}</p>
      </Show>
    </section>
  );
}

function Diagnostics() {
  const envs = useEnvironments();
  return (
    <div class="page diagnostics">
      <h1>Diagnostics</h1>
      <For each={envs.list()} fallback={<p class="muted">No environments.</p>}>
        {(env) => <EnvDiagnostics env={env} />}
      </For>
      <section class="card" aria-label="Client errors">
        <header class="row">
          <h2 class="card-title">This client</h2>
          <span class="spacer" />
          <Button size="sm" variant="ghost" onClick={clearClientLog} disabled={clientLog().length === 0}>
            Clear
          </Button>
        </header>
        <p class="muted small">
          {navigator.userAgent} · build {import.meta.env.MODE}
        </p>
        <ul class="plain-list client-log">
          <For each={[...clientLog()].reverse()} fallback={<li class="muted">No errors this session.</li>}>
            {(e) => (
              <li>
                <time class="muted small">{new Date(e.atMs).toLocaleTimeString()}</time> <strong>{e.env}</strong> {e.message}
              </li>
            )}
          </For>
        </ul>
      </section>
    </div>
  );
}

export function register(): void {
  registerRoute({ path: "/diagnostics", component: Diagnostics });
}
