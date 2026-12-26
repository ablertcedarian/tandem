import { createMemo, createResource, createSignal, For, Match, onCleanup, Show, Switch } from "solid-js";
import type { McpImportReport, McpServerInfo, SignInChallenge } from "../../gen/proto";
import { registerSettingsPage } from "../../shell/extensions";
import { useEnvironments } from "../../shell/context";
import type { Environment } from "../../state/environment";
import { RpcFailure } from "../../state/environment";
import { loopbackRedirectPort } from "../../state/ports";
import { Button, Input, TextArea, toast } from "../../ui";
import {
  type AddForm,
  buildAdd,
  callbackLooksValid,
  canSignIn,
  describeTransport,
  emptyAddForm,
  importHasChanges,
  oauthClientSecrets,
  scopeLabel,
  secretGroups,
  secretNameError,
  statusClass,
  statusLabel,
} from "./model";

/**
 * MCP servers per environment (SPEC §7): every server the daemon's gateway fronts, its status,
 * sign-in (open the URL on any device, paste the final redirect back), import from Claude and
 * Codex config with the project trust prompt, manual add, and secrets referenced as
 * `${secret:NAME}`. Sign-ins and secrets live on the daemon, not in this browser.
 */

function message(e: unknown): string {
  if (e instanceof RpcFailure && e.error.code === "unimplemented") return "This daemon does not support it yet.";
  return e instanceof Error ? e.message : String(e);
}

/**
 * Sign-in for one server (SPEC §7). The daemon's redirect is a loopback URL on its own machine:
 * when that machine is reached over ssh, the desktop forwards the same port over the
 * ControlMaster first, so the browser's redirect lands on the daemon and the flow finishes by
 * itself. Otherwise (or when the port is busy here) the user pastes the final address back.
 */
function SignInPanel(props: { env: Environment; server: McpServerInfo; onDone: () => void }) {
  const [challenge, setChallenge] = createSignal<SignInChallenge | null>(null);
  const [pasted, setPasted] = createSignal("");
  const [busy, setBusy] = createSignal(false);
  const [forwarded, setForwarded] = createSignal<number | null>(null);
  const [forwardError, setForwardError] = createSignal<string | null>(null);
  let poll: ReturnType<typeof setInterval> | undefined;
  const stopWaiting = () => {
    if (poll) clearInterval(poll);
    poll = undefined;
    const port = forwarded();
    setForwarded(null);
    if (port !== null) void props.env.ports.release(port).catch(() => {});
  };
  onCleanup(stopWaiting);
  const finished = () => {
    stopWaiting();
    setChallenge(null);
    props.onDone();
  };
  // The loopback redirect completes the flow on the daemon; notice it from the server's status.
  const watch = () => {
    if (poll) return;
    poll = setInterval(() => {
      void props.env
        .call({ type: "mcp.list" }, { quiet: true })
        .then((r) => {
          const now = r.type === "mcp_servers" ? r.servers.find((x) => x.name === props.server.name) : undefined;
          if (now && now.status === "connected") {
            toast(`Signed in to ${props.server.name}`, "success");
            finished();
          }
        })
        .catch(() => {});
    }, 1500);
  };
  const start = async () => {
    setBusy(true);
    try {
      const r = await props.env.call({ type: "mcp.sign_in_start", name: props.server.name });
      if (r.type !== "sign_in") return;
      setChallenge(r.challenge);
      setForwardError(null);
      const port = loopbackRedirectPort(r.challenge.url);
      if (port !== null && props.env.ports.forwarded) {
        try {
          await props.env.ports.reach(port, { samePort: true });
          setForwarded(port);
        } catch (e) {
          setForwardError(message(e));
        }
      }
      watch();
    } catch (e) {
      toast(message(e), "error");
    } finally {
      setBusy(false);
    }
  };
  const complete = async () => {
    const ch = challenge();
    if (!ch) return;
    setBusy(true);
    try {
      await props.env.call({ type: "mcp.sign_in_complete", name: props.server.name, flow_id: ch.flow_id, callback_url: pasted().trim() });
      toast(`Signed in to ${props.server.name}`, "success");
      finished();
    } catch (e) {
      toast(message(e), "error");
    } finally {
      setBusy(false);
    }
  };
  return (
    <Show
      when={challenge()}
      fallback={
        <Button size="sm" variant="primary" disabled={busy()} onClick={start}>
          Sign in
        </Button>
      }
    >
      {(ch) => (
        <div class="form">
          <p class="small">
            <a
              href={ch().url ?? "#"}
              target="_blank"
              rel="noopener noreferrer"
              onClick={(e) => {
                const url = ch().url;
                if (!url) return;
                e.preventDefault();
                props.env.ports.openExternal(url);
              }}
            >
              Open the sign-in page
            </a>{" "}
            <Show
              when={forwarded() !== null}
              fallback={
                <>
                  on any device. If this browser runs on the daemon's machine the page finishes by itself; otherwise copy the address the browser
                  ends on (it starts with <code>http://127.0.0.1</code>) and paste it here.
                </>
              }
            >
              <span data-testid="oauth-forwarded">
                in this machine's browser. Port {forwarded()} is forwarded to {props.env.label}, so the sign-in finishes by itself.
              </span>
            </Show>
          </p>
          <Show when={forwardError()}>
            {(e) => <p class="small muted">Could not forward the sign-in redirect ({e()}); paste the final address instead.</p>}
          </Show>
          <Input
            label="Final address"
            placeholder="http://127.0.0.1:…/oauth/callback?code=…&state=…"
            value={pasted()}
            onInput={(e) => setPasted(e.currentTarget.value)}
          />
          <div class="row">
            <Button size="sm" variant="primary" disabled={busy() || !callbackLooksValid(pasted())} onClick={complete}>
              Finish sign-in
            </Button>
            <Button size="sm" variant="ghost" onClick={finished}>
              Done in browser
            </Button>
          </div>
        </div>
      )}
    </Show>
  );
}

function ServerRow(props: { env: Environment; server: McpServerInfo; refetch: () => void }) {
  const s = () => props.server;
  const remove = async () => {
    try {
      await props.env.call({ type: "mcp.remove", name: s().name, scope: s().scope });
      props.refetch();
    } catch (e) {
      toast(message(e), "error");
    }
  };
  return (
    <li class="list-item">
      <div class="row">
        <strong>{s().name}</strong>
        <span class={`badge ${statusClass(s().status)}`}>{statusLabel(s().status)}</span>
        <Show when={(s().tool_count ?? 0) > 0}>
          <span class="muted small">{s().tool_count} tools</span>
        </Show>
        <Show when={s().shared_with_members}>
          <span class="badge">shared</span>
        </Show>
      </div>
      <div class="muted small">
        {describeTransport(s().transport)} · {scopeLabel(s().scope, props.env.projects())}
        <Show when={s().source}> · from {s().source}</Show>
      </div>
      <Show when={s().status === "error" && s().error}>
        <p class="status-error small">{s().error}</p>
      </Show>
      <div class="row">
        <Show when={canSignIn(s())}>
          <SignInPanel env={props.env} server={s()} onDone={props.refetch} />
        </Show>
        <Button size="sm" variant="danger" onClick={remove}>
          Remove
        </Button>
      </div>
    </li>
  );
}

function ImportPanel(props: { env: Environment; refetch: () => void }) {
  const [report, setReport] = createSignal<McpImportReport | null>(null);
  const [trust, setTrust] = createSignal<string[]>([]);
  const run = async (dryRun: boolean) => {
    try {
      const r = await props.env.call({ type: "mcp.import", dry_run: dryRun, trust: dryRun ? [] : trust() });
      if (r.type !== "mcp_import") return;
      if (dryRun) {
        setReport(r.report);
        setTrust([]);
      } else {
        setReport(null);
        toast(`Imported ${r.report.added.length + r.report.updated.length} servers`, "success");
        props.refetch();
      }
    } catch (e) {
      toast(message(e), "error");
    }
  };
  return (
    <div class="form">
      <Show
        when={report()}
        fallback={
          <Button size="sm" onClick={() => run(true)}>
            Import from Claude and Codex…
          </Button>
        }
      >
        {(r) => (
          <>
            <Show when={!importHasChanges(r())}>
              <p class="muted small">Nothing new to import.</p>
            </Show>
            <Show when={r().added.length}>
              <p class="small">New: {r().added.join(", ")}</p>
            </Show>
            <Show when={r().updated.length}>
              <p class="small">Changed: {r().updated.join(", ")}</p>
            </Show>
            <Show when={r().needs_trust.length}>
              <p class="small">
                These come from a project's <code>.mcp.json</code> and run commands from that repository. Trust only ones you
                recognize:
              </p>
              <For each={r().needs_trust}>
                {(name) => (
                  <label class="radio">
                    <input
                      type="checkbox"
                      checked={trust().includes(name)}
                      onChange={(e) =>
                        setTrust((t) => (e.currentTarget.checked ? [...t, name] : t.filter((x) => x !== name)))
                      }
                    />{" "}
                    {name}
                  </label>
                )}
              </For>
            </Show>
            <Show when={r().skipped.length}>
              <details class="small muted">
                <summary>{r().skipped.length} skipped</summary>
                <ul class="plain-list">
                  <For each={r().skipped}>
                    {(s) => (
                      <li>
                        {s.name}: {s.reason}
                      </li>
                    )}
                  </For>
                </ul>
              </details>
            </Show>
            <div class="row">
              <Button size="sm" variant="primary" disabled={!importHasChanges(r())} onClick={() => run(false)}>
                Import
              </Button>
              <Button size="sm" variant="ghost" onClick={() => setReport(null)}>
                Cancel
              </Button>
            </div>
          </>
        )}
      </Show>
    </div>
  );
}

function AddPanel(props: { env: Environment; refetch: () => void }) {
  const [open, setOpen] = createSignal(false);
  const [form, setForm] = createSignal<AddForm>(emptyAddForm());
  const [error, setError] = createSignal<string | null>(null);
  const set = (patch: Partial<AddForm>) => setForm((f) => ({ ...f, ...patch }));
  const submit = async (e: Event) => {
    e.preventDefault();
    const built = buildAdd(form());
    if ("error" in built) return setError(built.error);
    setError(null);
    try {
      // The client first: the server's first connect may start the OAuth flow.
      for (const s of oauthClientSecrets(form())) await props.env.call({ type: "mcp.secret_set", name: s.name, value: s.value });
      await props.env.call(built.rpc);
      setForm(emptyAddForm());
      setOpen(false);
      props.refetch();
    } catch (err) {
      setError(message(err));
    }
  };
  return (
    <Show
      when={open()}
      fallback={
        <Button size="sm" onClick={() => setOpen(true)}>
          Add server…
        </Button>
      }
    >
      <form class="form" onSubmit={submit}>
        <Input label="Name" value={form().name} onInput={(e) => set({ name: e.currentTarget.value })} />
        <div class="radio-group">
          <label class="radio">
            <input type="radio" checked={form().kind === "http"} onChange={() => set({ kind: "http" })} /> Remote (HTTP)
          </label>
          <label class="radio">
            <input type="radio" checked={form().kind === "stdio"} onChange={() => set({ kind: "stdio" })} /> Local command
          </label>
        </div>
        <Switch>
          <Match when={form().kind === "http"}>
            <Input label="URL" placeholder="https://mcp.example.com/mcp" value={form().url} onInput={(e) => set({ url: e.currentTarget.value })} />
            <details class="field">
              <summary class="small">OAuth client (only for servers that need their own app, like Slack)</summary>
              <Input label="Client ID" autocomplete="off" value={form().clientId} onInput={(e) => set({ clientId: e.currentTarget.value })} />
              <Input
                label="Client secret"
                type="password"
                autocomplete="off"
                value={form().clientSecret}
                onInput={(e) => set({ clientSecret: e.currentTarget.value })}
              />
              <span class="field-hint">Register the redirect URL the sign-in shows (http://127.0.0.1:&lt;port&gt;/oauth/callback) in that app.</span>
            </details>
          </Match>
          <Match when={form().kind === "stdio"}>
            <Input
              label="Command"
              placeholder="npx -y @example/mcp-server"
              value={form().command}
              onInput={(e) => set({ command: e.currentTarget.value })}
            />
          </Match>
        </Switch>
        <div class="field">
          <span class="field-label">{form().kind === "http" ? "Headers (Header: value)" : "Environment (NAME=value)"}</span>
          <TextArea rows={3} value={form().vars} onInput={(e) => set({ vars: e.currentTarget.value })} />
          <span class="field-hint">Reference secrets as {"${secret:NAME}"} and environment variables as {"${VAR}"}.</span>
        </div>
        <div class="field">
          <span class="field-label">Available in</span>
          <select class="input" value={form().scope} onChange={(e) => set({ scope: e.currentTarget.value })}>
            <option value="global">All projects</option>
            <For each={props.env.projects()}>{(p) => <option value={p.project_id}>{p.name}</option>}</For>
          </select>
        </div>
        <Show when={error()}>
          <p class="status-error small">{error()}</p>
        </Show>
        <div class="row">
          <Button type="submit" size="sm" variant="primary">
            Add
          </Button>
          <Button size="sm" variant="ghost" onClick={() => setOpen(false)}>
            Cancel
          </Button>
        </div>
      </form>
    </Show>
  );
}

function SecretsPanel(props: { env: Environment; reloads: number }) {
  const [name, setName] = createSignal("");
  const [value, setValue] = createSignal("");
  const [asking, setAsking] = createSignal<string | null>(null);
  const [res, { refetch }] = createResource(
    () => ({ env: props.env, n: props.reloads }),
    ({ env }) => env.call({ type: "mcp.secret_list" }, { quiet: true }),
  );
  const listed = () => {
    if (res.error) return null;
    const r = res.latest;
    return r?.type === "mcp_secrets" ? r : null;
  };
  const groups = createMemo(() => secretGroups(listed()?.secrets ?? []));
  const set = async (key: string, v: string | null) => {
    try {
      await props.env.call({ type: "mcp.secret_set", name: key, value: v });
      toast(v === null ? `Deleted ${key}` : `Saved ${key}`, "success");
      void refetch();
      return true;
    } catch (e) {
      toast(message(e), "error");
      return false;
    }
  };
  const save = async () => {
    const key = name().trim();
    const err = secretNameError(key);
    if (err) return toast(err, "warning");
    // Pasted keys often carry a trailing newline or space, which no server accepts.
    if (await set(key, value().trim())) {
      setName("");
      setValue("");
    }
  };
  return (
    <section class="secrets" aria-label="Tokens and secrets" data-testid="mcp-secrets">
      <h3>Tokens and secrets</h3>
      <p class="muted small">
        Only names are listed; values are never shown again. Agents in threads you start can use your own keys without asking, through
        tandem's <code>request_secret</code> tool. Delete a key to stop that.
        <Show when={listed()}>{(l) => <> Kept on {props.env.label} in: {l().store}.</>}</Show>
      </p>
      <Show when={res.error as unknown}>{(e) => <p class="muted small">Could not list them: {message(e())}</p>}</Show>
      <Show when={listed() && groups().length === 0}>
        <p class="muted small">Nothing stored yet.</p>
      </Show>
      <For each={groups()}>
        {(g) => (
          <>
            <h4 class="muted small">{g.title}</h4>
            <ul class="plain-list">
              <For each={g.rows}>
                {(r) => (
                  <li class="secret-row" classList={{ "is-unused": r.unused }}>
                    <div class="secret-text" title={r.name}>
                      <strong>{r.title}</strong> <span class="muted small">{r.detail}</span>
                    </div>
                    <Show when={r.deletable}>
                      <Show
                        when={asking() === r.name}
                        fallback={
                          <Button size="sm" variant="ghost" aria-label={`Delete ${r.name}`} onClick={() => setAsking(r.name)}>
                            Delete
                          </Button>
                        }
                      >
                        <Button size="sm" variant="ghost" onClick={() => setAsking(null)}>
                          Keep
                        </Button>
                        <Button
                          size="sm"
                          variant="danger"
                          onClick={() => {
                            setAsking(null);
                            void set(r.name, null);
                          }}
                        >
                          Delete for good
                        </Button>
                      </Show>
                    </Show>
                  </li>
                )}
              </For>
            </ul>
          </>
        )}
      </For>
      <details>
        <summary class="small">Add or replace a secret</summary>
        <div class="form">
          <Input label="Name" placeholder="github/token" value={name()} onInput={(e) => setName(e.currentTarget.value)} />
          <Input label="Value" type="password" autocomplete="off" value={value()} onInput={(e) => setValue(e.currentTarget.value)} />
          <div class="row">
            <Button size="sm" variant="primary" disabled={!value().trim()} onClick={() => void save()}>
              Save
            </Button>
          </div>
        </div>
      </details>
    </section>
  );
}

function EnvMcp(props: { env: Environment }) {
  const [res, { refetch }] = createResource(
    () => (props.env.state() === "connected" ? props.env : null),
    (e) => e.call({ type: "mcp.list" }, { quiet: true }),
  );
  const servers = () => {
    const r = res.latest;
    return r?.type === "mcp_servers" ? r.servers : [];
  };
  const [reloads, setReloads] = createSignal(0);
  const reload = () => {
    setReloads((n) => n + 1);
    void refetch();
  };
  // Status pushes (connected, needs sign-in, tool counts) from any client or the gateway.
  onCleanup(
    props.env.onShellChange((c) => {
      if (c.type === "mcp_upsert") reload();
    }),
  );
  return (
    <section class="card">
      <h2 class="card-title">{props.env.label}</h2>
      <Switch>
        <Match when={props.env.state() !== "connected"}>
          <p class="muted">{props.env.state()}</p>
        </Match>
        <Match when={res.error as unknown}>{(e) => <p class="muted">{message(e())}</p>}</Match>
        <Match when={res.latest === undefined}>
          <p class="muted">Loading…</p>
        </Match>
        <Match when={true}>
          <ul class="plain-list">
            <For each={servers()} fallback={<li class="muted">No MCP servers yet.</li>}>
              {(s) => <ServerRow env={props.env} server={s} refetch={reload} />}
            </For>
          </ul>
          <div class="row">
            <ImportPanel env={props.env} refetch={reload} />
            <AddPanel env={props.env} refetch={reload} />
            <Button size="sm" variant="ghost" onClick={reload}>
              Refresh
            </Button>
          </div>
          <SecretsPanel env={props.env} reloads={reloads()} />
        </Match>
      </Switch>
    </section>
  );
}

function McpPage() {
  const envs = useEnvironments();
  return (
    <Show when={envs.list().length > 0} fallback={<p class="muted">Connect an environment to manage this.</p>}>
      <For each={envs.list()}>{(env) => <EnvMcp env={env} />}</For>
    </Show>
  );
}

export function register(): void {
  registerSettingsPage({ id: "mcp", title: "MCP servers", scope: "daemon", order: 20, component: McpPage });
}
