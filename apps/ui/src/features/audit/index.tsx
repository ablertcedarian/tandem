import { useSearchParams } from "@solidjs/router";
import { createEffect, createSignal, For, on, Show } from "solid-js";
import type { AuditEntry } from "../../gen/proto";
import { useEnvironments } from "../../shell/context";
import { registerSettingsPage } from "../../shell/extensions";
import type { Environment } from "../../state/environment";
import { displayName, isOwnerPrincipal } from "../../state/roles";
import { Button, toast } from "../../ui";
import { ACTION_LABEL, type AuditFilter, filterEntries, formatTime, mergePage, WARNING_ACTIONS } from "./model";

/**
 * The audit log (SPEC §10.3): every member action and every refusal the daemon recorded,
 * newest first, paged with `audit.list{before}`, for the whole daemon or one session. Rows hold
 * who, what and on what, never message content or secrets.
 */

const PAGE = 100;

function EnvAudit(props: { env: Environment; thread: string | null; onThread: (t: string | null) => void }) {
  const env = props.env;
  const [entries, setEntries] = createSignal<AuditEntry[]>([]);
  const [next, setNext] = createSignal<number | null>(null);
  const [loading, setLoading] = createSignal(false);
  const [filter, setFilter] = createSignal<AuditFilter>("all");
  const titleOf = (id: string | null | undefined) => (id ? (env.allThreads().find((t) => t.thread_id === id)?.title ?? id.slice(0, 8)) : "");
  const load = async (before: number | null) => {
    setLoading(true);
    try {
      const r = await env.call({ type: "audit.list", thread_id: props.thread, before, limit: PAGE }, { quiet: true });
      if (r.type === "audit") {
        setEntries((held) => (before === null ? r.entries : mergePage(held, r.entries)));
        setNext(r.next_before ?? null);
      }
    } catch (e) {
      toast((e as Error).message, "error");
    } finally {
      setLoading(false);
    }
  };
  createEffect(
    on([() => env.state(), () => props.thread], ([state]) => {
      if (state === "connected") void load(null);
    }),
  );
  const shown = () => filterEntries(entries(), filter());
  return (
    <section class="env-section audit" data-testid="audit">
      <h2>{env.label}</h2>
      <div class="row">
        <label class="field field-inline">
          <span class="field-label">Session</span>
          <select class="input input-sm" aria-label="Session" value={props.thread ?? ""} onChange={(e) => props.onThread(e.currentTarget.value || null)}>
            <option value="">All sessions and the daemon</option>
            <For each={env.allThreads()}>{(t) => <option value={t.thread_id}>{t.title}</option>}</For>
          </select>
        </label>
        <label class="field field-inline">
          <span class="field-label">Show</span>
          <select class="input input-sm" aria-label="Show" value={filter()} onChange={(e) => setFilter(e.currentTarget.value as AuditFilter)}>
            <option value="all">Everything</option>
            <option value="people">People only</option>
            <option value="refusals">Refusals and limits</option>
          </select>
        </label>
        <Button size="sm" variant="ghost" disabled={loading()} onClick={() => void load(null)}>
          Refresh
        </Button>
      </div>
      <table class="audit-table">
        <thead>
          <tr>
            <th>When</th>
            <th>Who</th>
            <th>What</th>
            <th>Session</th>
            <th>Detail</th>
          </tr>
        </thead>
        <tbody>
          <For
            each={shown()}
            fallback={
              <tr>
                <td colSpan={5} class="muted">
                  {loading() ? "Loading…" : "Nothing recorded yet."}
                </td>
              </tr>
            }
          >
            {(e) => (
              <tr classList={{ "audit-warning": WARNING_ACTIONS.has(e.action) }} data-action={e.action}>
                <td class="mono small">{formatTime(e.at_ms)}</td>
                <td>
                  <bdi>{displayName(e.actor.name ?? e.actor.principal.slice(0, 8))}</bdi> <span class="muted small">{e.actor.kind}</span>
                </td>
                <td>{ACTION_LABEL[e.action] ?? e.action}</td>
                <td class="small">{titleOf(e.thread_id)}</td>
                <td class="small muted">
                  <bdi>{[e.target, e.detail].filter(Boolean).map((s) => displayName(s, "")).join(" · ")}</bdi>
                </td>
              </tr>
            )}
          </For>
        </tbody>
      </table>
      <Show when={next() !== null}>
        <Button size="sm" variant="secondary" disabled={loading()} onClick={() => void load(next())}>
          Load older
        </Button>
      </Show>
    </section>
  );
}

function AuditPage() {
  const envs = useEnvironments();
  const [params, setParams] = useSearchParams<{ thread?: string }>();
  const owned = () => envs.list().filter((e) => isOwnerPrincipal(e.welcome()?.principal));
  return (
    <Show when={owned().length > 0} fallback={<p class="muted">Connect to a daemon you own to read its audit log.</p>}>
      <p class="muted small">Who did what in shared sessions, and every request the daemon refused. Content and secrets are never recorded.</p>
      <For each={owned()}>{(env) => <EnvAudit env={env} thread={params.thread ?? null} onThread={(t) => setParams({ thread: t ?? undefined })} />}</For>
    </Show>
  );
}

export function register(): void {
  registerSettingsPage({ id: "audit", title: "Audit log", scope: "daemon", order: 45, component: AuditPage });
}
