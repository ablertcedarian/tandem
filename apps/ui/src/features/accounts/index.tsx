import { createEffect, createResource, createSignal, For, Match, onCleanup, onMount, Show, Switch } from "solid-js";
import { A } from "@solidjs/router";
import type { AccountInfo, AccountKind, HarnessKind, SignInChallenge, SignInMethod, UsageSnapshot } from "../../gen/proto";
import { registerPanel, registerSettingsPage, type ThreadContext } from "../../shell/extensions";
import { useEnvironments } from "../../shell/context";
import type { Environment } from "../../state/environment";
import { RpcFailure } from "../../state/environment";
import { Button, Input, toast } from "../../ui";
import { harnessLabel } from "../selection/model";
import {
  type AccountsView,
  accountKinds,
  applyShellChange,
  authClass,
  authLabel,
  canSubmitSecret,
  continueTargets,
  emptyView,
  failedRunHint,
  failedRunText,
  formatReset,
  kindLabel,
  meters,
  methodLabel,
  needsSignIn,
  signInHeadline,
  signInMethods,
  usageLimit,
} from "./model";

/**
 * Accounts per environment (docs/ACCOUNTS.md): each harness login the daemon holds, its auth
 * state and usage meters, adding one, and the daemon-run sign-in (open the URL or enter the code
 * on any device; paste a code or key back when the flow needs it). Keys are sent once and never
 * shown again.
 */

function message(e: unknown): string {
  if (e instanceof RpcFailure && e.error.code === "unimplemented") return "This daemon does not support it yet.";
  return e instanceof Error ? e.message : String(e);
}

function SignIn(props: { env: Environment; account: AccountInfo; pending?: SignInChallenge; onDone: () => void }) {
  const methods = () => signInMethods(props.account.harness.kind, props.account.kind);
  // `method` is null for a flow another device started (only its challenge is pushed).
  const [flow, setFlow] = createSignal<{ method: SignInMethod | null; challenge: SignInChallenge } | null>(null);
  createEffect(() => {
    const p = props.pending;
    if (p && flow()?.challenge.flow_id !== p.flow_id) setFlow({ method: null, challenge: p });
  });
  const asksForKey = (f: { method: SignInMethod | null; challenge: SignInChallenge }) =>
    f.method === "api_key" || (f.method === null && f.challenge.paste_back === true && !f.challenge.url);
  const [secret, setSecret] = createSignal("");
  const [busy, setBusy] = createSignal(false);
  const start = async (method: SignInMethod) => {
    setBusy(true);
    try {
      const r = await props.env.call({ type: "account.sign_in_start", account_id: props.account.account_id, method });
      if (r.type === "sign_in") setFlow({ method, challenge: r.challenge });
    } catch (e) {
      toast(message(e), "error");
    } finally {
      setBusy(false);
    }
  };
  const complete = async () => {
    const f = flow();
    if (!f) return;
    setBusy(true);
    try {
      await props.env.call({
        type: "account.sign_in_complete",
        account_id: props.account.account_id,
        flow_id: f.challenge.flow_id,
        secret: secret().trim() || null,
      });
      toast(`${props.account.label} is signed in`, "success");
      setFlow(null);
      props.onDone();
    } catch (e) {
      toast(message(e), "error");
    } finally {
      setSecret("");
      setBusy(false);
    }
  };
  return (
    <Show
      when={flow()}
      fallback={
        <For each={methods()}>
          {(m) => (
            <Button size="sm" variant="primary" disabled={busy()} onClick={() => start(m)}>
              {methodLabel(m, props.account.kind)}
            </Button>
          )}
        </For>
      }
    >
      {(f) => (
        <div class="form">
          <Show when={f().challenge.url}>
            <p class="small">
              <a
                href={f().challenge.url ?? "#"}
                target="_blank"
                rel="noopener noreferrer"
                // The desktop webview opens no new window for target=_blank: hand the page to
                // the shell (system browser), as the MCP sign-in does.
                onClick={(e) => {
                  const url = f().challenge.url;
                  if (!url) return;
                  e.preventDefault();
                  props.env.ports.openExternal(url);
                }}
              >
                Open the sign-in page
              </a>{" "}
              on any device.
            </p>
          </Show>
          <Show when={f().challenge.user_code}>
            <p class="small">
              Enter the code <code>{f().challenge.user_code}</code>
            </p>
          </Show>
          <Show when={f().method === "api_key" || f().challenge.paste_back}>
            <Input
              label={asksForKey(f()) ? "Key or token" : "Code from the browser"}
              type="password"
              autocomplete="off"
              value={secret()}
              onInput={(e) => setSecret(e.currentTarget.value)}
            />
          </Show>
          <div class="row">
            <Button
              size="sm"
              variant="primary"
              disabled={busy() || !canSubmitSecret(f().method ?? "browser", secret(), f().challenge.paste_back ?? false)}
              onClick={complete}
            >
              {f().method === "api_key" || f().challenge.paste_back ? "Finish sign-in" : "I've signed in"}
            </Button>
            <Button size="sm" variant="ghost" onClick={() => setFlow(null)}>
              Cancel
            </Button>
          </div>
        </div>
      )}
    </Show>
  );
}

function Usage(props: { env: Environment; account: AccountInfo; live?: UsageSnapshot }) {
  const [fetched, setUsage] = createSignal<UsageSnapshot | null>(null);
  // Pushed meters (shell `usage`) win over a fetched snapshot once they arrive.
  const usage = () => props.live ?? fetched();
  const load = async () => {
    try {
      const r = await props.env.call({ type: "account.usage", account_id: props.account.account_id }, { quiet: true });
      if (r.type === "usage") setUsage(r.usage);
    } catch {
      // Meters are a convenience; the account row still renders.
    }
  };
  // Loaded with the page: usage belongs on every account without a click.
  createEffect(() => {
    if (props.account.auth === "signed_in" && !props.live) void load();
  });
  return (
    <Show when={usage()} fallback={<p class="muted small">{props.account.auth === "signed_in" ? "Loading usage…" : "Sign in to see usage."}</p>}>
      {(u) => (
        <ul class="plain-list small">
          <For
            each={meters(u(), Date.now())}
            fallback={<li class="muted">No usage reported yet; the CLI reports it once this account runs a session.</li>}
          >
            {(m) => (
              <li>
                {m.label}: <meter min={0} max={100} low={80} high={99} optimum={0} value={m.percent} /> {m.percent}%
                <Show when={m.resets}> · resets {m.resets}</Show>
              </li>
            )}
          </For>
        </ul>
      )}
    </Show>
  );
}

function AccountRow(props: { env: Environment; account: AccountInfo; view: AccountsView; refetch: () => void }) {
  const a = () => props.account;
  const remove = async () => {
    try {
      await props.env.call({ type: "account.remove", account_id: a().account_id });
      props.refetch();
    } catch (e) {
      toast(message(e), "error");
    }
  };
  return (
    <li class="list-item">
      <div class="row">
        <strong>{a().label}</strong>
        <span class="muted small">
          {a().harness.kind} · {kindLabel(a().kind)}
        </span>
        <span class={`badge ${authClass(a())}`}>{authLabel(a())}</span>
        <Show when={a().is_default}>
          <span class="badge">default</span>
        </Show>
      </div>
      <Show when={a().identity}>
        <div class="muted small">{a().identity}</div>
      </Show>
      <div class="row">
        <Show when={a().auth !== "signed_in" || props.view.flows[a().account_id]}>
          <SignIn
            env={props.env}
            account={a()}
            pending={props.view.flows[a().account_id]?.challenge}
            onDone={props.refetch}
          />
        </Show>
        <Show when={a().auth === "signed_in"}>
          <Usage env={props.env} account={a()} live={props.view.usage[a().account_id]} />
        </Show>
        <Show when={!a().is_default}>
          <Button size="sm" variant="danger" onClick={remove}>
            Remove
          </Button>
        </Show>
      </div>
    </li>
  );
}

function AddAccount(props: { env: Environment; refetch: () => void }) {
  const [open, setOpen] = createSignal(false);
  const [harness, setHarness] = createSignal<HarnessKind>("claude");
  const [kind, setKind] = createSignal<AccountKind>("subscription");
  const [label, setLabel] = createSignal("");
  const submit = async (e: Event) => {
    e.preventDefault();
    if (!label().trim()) return toast("Give the account a label.", "warning");
    try {
      await props.env.call({ type: "account.add", harness: { kind: harness() }, label: label().trim(), kind: kind() });
      setLabel("");
      setOpen(false);
      props.refetch();
    } catch (err) {
      toast(message(err), "error");
    }
  };
  return (
    <Show
      when={open()}
      fallback={
        <Button size="sm" onClick={() => setOpen(true)}>
          Add account…
        </Button>
      }
    >
      <form class="form" onSubmit={submit}>
        <div class="field">
          <span class="field-label">Harness</span>
          <select
            class="input"
            value={harness()}
            onChange={(e) => {
              setHarness(e.currentTarget.value as HarnessKind);
              setKind("subscription");
            }}
          >
            <option value="claude">Claude Code</option>
            <option value="codex">Codex</option>
          </select>
        </div>
        <div class="field">
          <span class="field-label">Kind</span>
          <select class="input" value={kind()} onChange={(e) => setKind(e.currentTarget.value as AccountKind)}>
            <For each={accountKinds(harness())}>{(k) => <option value={k}>{kindLabel(k)}</option>}</For>
          </select>
        </div>
        <Input label="Label" placeholder="Work" value={label()} onInput={(e) => setLabel(e.currentTarget.value)} />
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

/** `accounts.auto_switch`: move a thread to the next subscription when one runs out. */
function AutoSwitchToggle(props: { env: Environment }) {
  const on = () => props.env.daemonSettings()?.["accounts.auto_switch"] !== false;
  onMount(() => void props.env.call({ type: "settings.get", scope: { type: "daemon" } }, { quiet: true }).catch(() => {}));
  const set = (value: boolean) =>
    props.env
      .call({ type: "settings.set", scope: { type: "daemon" }, key: "accounts.auto_switch", value })
      .catch((e) => toast(`Auto-switch: ${message(e)}`, "warning"));
  return (
    <label class="checkbox auto-switch" data-testid="auto-switch">
      <input type="checkbox" checked={on()} onChange={(e) => void set(e.currentTarget.checked)} />
      <span>
        <strong>Switch accounts when one runs out</strong>
        <span class="muted small">
          {" "}
          When a subscription hits its usage limit, the thread continues on the next signed-in account of the same agent, with the conversation handed over. The
          default login goes first unless you set it to go last, then added accounts in the order you added them.
        </span>
      </span>
    </label>
  );
}

/** `accounts.own_login_last`: spend added accounts before the machine's own login. */
function OwnLoginLastToggle(props: { env: Environment }) {
  const on = () => props.env.daemonSettings()?.["accounts.own_login_last"] === true;
  const set = (value: boolean) =>
    props.env
      .call({ type: "settings.set", scope: { type: "daemon" }, key: "accounts.own_login_last", value })
      .catch((e) => toast(`Account order: ${message(e)}`, "warning"));
  return (
    <label class="checkbox auto-switch" data-testid="own-login-last">
      <input type="checkbox" checked={on()} onChange={(e) => void set(e.currentTarget.checked)} />
      <span>
        <strong>Use the default login last</strong>
        <span class="muted small">
          {" "}
          New threads and subagents start on the accounts you added, and use the default login only when those run out. Threads already started keep their account.
        </span>
      </span>
    </label>
  );
}

function EnvAccounts(props: { env: Environment }) {
  const [res, { refetch }] = createResource(
    () => (props.env.state() === "connected" ? props.env : null),
    (e) => e.call({ type: "account.list" }, { quiet: true }),
  );
  // The listed accounts, then kept live from the shell stream: auth changes, meters and
  // sign-ins started on any device arrive without polling.
  const [view, setView] = createSignal<AccountsView>(emptyView);
  createEffect(() => {
    const r = res.latest;
    if (r?.type === "accounts") setView((v) => ({ ...v, accounts: r.accounts }));
  });
  onCleanup(props.env.onShellChange((c) => setView((v) => applyShellChange(v, c))));
  const accounts = () => view().accounts;
  const reload = () => void refetch();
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
          <AutoSwitchToggle env={props.env} />
          <OwnLoginLastToggle env={props.env} />
          <ul class="plain-list">
            <For each={accounts()} fallback={<li class="muted">No accounts.</li>}>
              {(a) => <AccountRow env={props.env} account={a} view={view()} refetch={reload} />}
            </For>
          </ul>
          <div class="row">
            <AddAccount env={props.env} refetch={reload} />
            <Button size="sm" variant="ghost" onClick={reload}>
              Refresh
            </Button>
          </div>
        </Match>
      </Switch>
    </section>
  );
}

function AccountsPage() {
  const envs = useEnvironments();
  return (
    <Show when={envs.list().length > 0} fallback={<p class="muted">Connect an environment to manage this.</p>}>
      <For each={envs.list()}>{(env) => <EnvAccounts env={env} />}</For>
    </Show>
  );
}

/**
 * Shown above the composer when the thread's last run stopped at a provider usage limit
 * (SPEC §6): resume on the same account once the limit resets, or continue on another signed-in
 * account of the same harness. Any client watching the thread can answer.
 */
/** Why the last run failed, so an errored thread is not a silent red dot. */
function FailedRunBanner(props: Partial<ThreadContext>) {
  const thread = () => (props.env && props.threadId ? props.env.thread(props.threadId) : null);
  const failure = () => {
    const o = thread()?.lastOutcome() ?? null;
    return o?.type === "failed" ? o.message : null;
  };
  const agent = () => {
    const h = thread()?.summary()?.selection.harness;
    return h ? harnessLabel(h) : "The agent";
  };
  return (
    <Show when={failure()}>
      {(m) => (
        <Show
          when={needsSignIn(m())}
          fallback={
            <div class="card" role="alert">
              <p>
                <strong>The last turn failed.</strong> {failedRunText(m(), agent())}
              </p>
              <Show when={failedRunHint(failedRunText(m(), agent()))}>{(hint) => <p class="muted small">{hint()}</p>}</Show>
            </div>
          }
        >
          <div class="card signin-card" role="alert">
            <p>
              <strong>{signInHeadline(m())}</strong>
            </p>
            <p class="muted small">Sign it in again, then send your message again.</p>
            <div class="row">
              <A class="btn btn-primary btn-sm" href="/settings/accounts">
                Open Accounts
              </A>
            </div>
          </div>
        </Show>
      )}
    </Show>
  );
}

function UsageLimitBanner(props: Partial<ThreadContext>) {
  const thread = () => (props.env && props.threadId ? props.env.thread(props.threadId) : null);
  const limit = () => usageLimit(thread()?.lastOutcome() ?? null);
  const agent = () => {
    const h = thread()?.summary()?.selection.harness;
    return h ? harnessLabel(h) : "The agent";
  };
  const [armed, setArmed] = createSignal(false);
  const [target, setTarget] = createSignal("");
  const [busy, setBusy] = createSignal(false);
  // The same cached list the selection bar reads.
  const accounts = () =>
    limit() && props.env
      ? props.env.cached("account.list", async () => {
          const r = await props.env!.call({ type: "account.list" }, { quiet: true });
          return r.type === "accounts" ? r.accounts : [];
        })
      : undefined;
  const targets = () => {
    const l = limit();
    const h = thread()?.summary()?.selection.harness;
    return l && h ? continueTargets(accounts() ?? [], h, l.account_id) : [];
  };
  const act = async (action: Parameters<typeof usageLimitCall>[1]) => {
    if (!props.env || !props.threadId) return;
    setBusy(true);
    try {
      await props.env.call(usageLimitCall(props.threadId, action));
      if (action.type === "resume_at_reset") setArmed(true);
      if (action.type === "cancel_resume") setArmed(false);
      if (action.type === "continue_on_account") toast("Continuing on the other account", "success");
    } catch (e) {
      toast(message(e), "error");
    } finally {
      setBusy(false);
    }
  };
  return (
    <Show when={limit()}>
      {(l) => (
        <div class="card" role="status">
          <p>
            {agent()} stopped at this account's usage limit
            <Show when={l().reset_ms} fallback="; it did not say when the limit resets. Try again later, or continue on another account.">
              {(r) => <>; it resets {formatReset(r(), Date.now())}.</>}
            </Show>
          </p>
          <div class="row">
            <Show
              when={armed()}
              fallback={
                <Button size="sm" variant="primary" disabled={busy() || !l().reset_ms} onClick={() => act({ type: "resume_at_reset" })}>
                  Resume at reset
                </Button>
              }
            >
              <span class="muted small">Will continue after the reset.</span>
              <Button size="sm" variant="ghost" disabled={busy()} onClick={() => act({ type: "cancel_resume" })}>
                Cancel
              </Button>
            </Show>
            <Show when={targets().length > 0}>
              <select class="input" aria-label="Account" value={target()} onChange={(e) => setTarget(e.currentTarget.value)}>
                <option value="">Another account…</option>
                <For each={targets()}>{(a) => <option value={a.account_id}>{a.label}</option>}</For>
              </select>
              <Button
                size="sm"
                disabled={busy() || !target()}
                onClick={() => act({ type: "continue_on_account", account_id: target() })}
              >
                Continue there
              </Button>
            </Show>
          </div>
        </div>
      )}
    </Show>
  );
}

function usageLimitCall(threadId: string, action: Extract<Parameters<Environment["call"]>[0], { type: "turn.usage_limit" }>["action"]) {
  return { type: "turn.usage_limit" as const, thread_id: threadId, action };
}

export function register(): void {
  registerSettingsPage({ id: "accounts", title: "Accounts", scope: "daemon", order: 10, component: AccountsPage });
  registerPanel({ id: "run-failed", slot: "thread-footer", title: "Run failed", order: 4, component: FailedRunBanner });
  registerPanel({ id: "usage-limit", slot: "thread-footer", title: "Usage limit", order: 5, component: UsageLimitBanner });
}
