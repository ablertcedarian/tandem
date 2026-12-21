import { A, useNavigate } from "@solidjs/router";
import { createResource, For, Show } from "solid-js";
import type { AccountInfo, HarnessInfo } from "../../gen/proto";
import { createThread } from "../../shell/actions";
import { threadPath, useEnvironments } from "../../shell/context";
import { DevEnvForm } from "../../shell/DevEnvForm";
import { registerPanel } from "../../shell/extensions";
import { prefs, updatePrefs } from "../../state/device";
import type { Environment } from "../../state/environment";
import { Button, Kbd, OrbitArt } from "../../ui";

/** The onboarding step a user is on (SPEC §11.1): connect, check agents, start a thread. */
export function onboardingStep(state: { envs: number; connected: number; threads: number; onboarded: boolean }): "connect" | "agents" | "start" | "done" {
  if (state.envs === 0) return "connect";
  if (state.onboarded || state.threads > 0) return "done";
  if (state.connected === 0) return "connect";
  return "agents";
}

function harnessName(h: HarnessInfo["harness"]): string {
  if (h.kind === "acp") return h.agent ?? "ACP agent";
  return h.kind === "claude" ? "Claude Code" : "Codex";
}

/** Installed agents and their sign-in state on one environment. */
function Agents(props: { env: Environment }) {
  const [data] = createResource(
    () => props.env.state() === "connected",
    async (ok): Promise<{ harnesses: HarnessInfo[]; accounts: AccountInfo[] } | null> => {
      if (!ok) return null;
      const [h, a] = await Promise.all([
        props.env.call({ type: "harness.list" }, { quiet: true }),
        props.env.call({ type: "account.list" }, { quiet: true }).catch(() => null),
      ]);
      return { harnesses: h.type === "harnesses" ? h.harnesses : [], accounts: a?.type === "accounts" ? a.accounts : [] };
    },
  );
  const accountsFor = (h: HarnessInfo) => (data()?.accounts ?? []).filter((a) => a.harness.kind === h.harness.kind && (a.harness.agent ?? null) === (h.harness.agent ?? null));
  return (
    <Show when={data()} fallback={<p class="muted">{props.env.state() === "connected" ? "Looking for agents…" : `${props.env.label} is ${props.env.state()}.`}</p>}>
      <ul class="agents" aria-label={`Agents on ${props.env.label}`}>
        <For each={data()!.harnesses} fallback={<li class="muted">No agents found. Install Claude Code, Codex, or an ACP agent on this machine.</li>}>
          {(h) => (
            <li class="agent" data-installed={h.installed}>
              <strong class="agent-name">{harnessName(h.harness)}</strong>
              <Show when={h.installed} fallback={<span class="badge status-error">not installed</span>}>
                <span class="muted small">{h.version ?? "unknown version"}</span>
                <Show when={!h.meets_floor}>
                  <span class="badge status-waiting_for_approval" title="Older than the version tandem supports">update needed</span>
                </Show>
              </Show>
              <For each={accountsFor(h)}>
                {(a) => (
                  <span class={`badge auth-${a.auth}`} title={a.identity ?? undefined}>
                    {a.label}: {a.auth.replace("_", " ")}
                  </span>
                )}
              </For>
            </li>
          )}
        </For>
      </ul>
      <p class="muted small">
        Sign in with each agent's own CLI (for example <code>claude</code> then <code>/login</code>); tandem uses the logins you already have.
      </p>
    </Show>
  );
}

function Welcome() {
  const envs = useEnvironments();
  const navigate = useNavigate();
  const connected = () => envs.list().filter((e) => e.state() === "connected");
  const step = () =>
    onboardingStep({
      envs: envs.list().length,
      connected: connected().length,
      threads: envs.list().reduce((n, e) => n + e.threadList().length, 0),
      onboarded: prefs().onboarded,
    });
  const start = async () => {
    const env = connected()[0];
    if (!env) return;
    updatePrefs((p) => ({ ...p, onboarded: true }));
    const id = await createThread(env, null);
    if (id) navigate(threadPath(env.id, id));
  };
  return (
    <div class="onboarding" data-step={step()}>
      <header class="hero">
        <div class="hero-copy">
          <p class="eyebrow">Ride along</p>
          <h1 class="display">
            Welcome to <em>tandem</em>
          </h1>
          <p class="lede">One window for every coding agent you are signed in to, on this machine or your devbox.</p>
        </div>
        <OrbitArt class="hero-art" width={260} />
      </header>
      <Show when={step() !== "done"}>
        <ol class="steps" aria-label="Getting started">
          <li classList={{ current: step() === "connect", done: step() !== "connect" }} aria-current={step() === "connect" ? "step" : undefined}>
            Connect to a daemon
          </li>
          <li classList={{ current: step() === "agents" }} aria-current={step() === "agents" ? "step" : undefined}>
            Check your agents
          </li>
          <li>Start a thread</li>
        </ol>
      </Show>
      <Show when={envs.list().length === 0 || (step() === "connect" && connected().length === 0)}>
        <section class="card">
          <h2 class="card-title">Connect to a daemon</h2>
          <Show
            when={envs.list().length === 0}
            fallback={
              <p class="muted">
                Waiting for {envs.list().map((e) => `${e.label} (${e.state()})`).join(", ")}. <A href="/diagnostics">Diagnostics</A>
              </p>
            }
          >
            <p class="muted">
              Start one with <code>tandemd serve --dev-ws 7777</code> and paste the token from the <code>dev-ws.json</code> it names.
            </p>
            <DevEnvForm />
          </Show>
        </section>
      </Show>
      <Show when={connected().length > 0}>
        <section class="card">
          <h2 class="card-title">Agents</h2>
          <For each={connected()}>
            {(env) => (
              <>
                <Show when={connected().length > 1}>
                  <h3>{env.label}</h3>
                </Show>
                <Agents env={env} />
              </>
            )}
          </For>
          <div class="row">
            <Button variant="primary" onClick={() => void start()}>
              Start a thread
            </Button>
            <Show when={step() !== "done"}>
              <Button variant="ghost" onClick={() => updatePrefs((p) => ({ ...p, onboarded: true }))}>
                Skip
              </Button>
            </Show>
            <span class="muted small hero-keys">
              <Kbd keys={["Mod", "K"]} /> search · <Kbd keys={["Mod", "Alt", "N"]} /> new thread
            </span>
          </div>
        </section>
      </Show>
    </div>
  );
}

export function register(): void {
  registerPanel({ id: "welcome", slot: "home", title: "Welcome", component: Welcome });
}
