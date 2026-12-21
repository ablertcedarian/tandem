import { createResource, For, type JSX, Match, Show, Switch } from "solid-js";
import type { Rpc, RpcOk } from "../gen/proto";
import type { Environment } from "../state/environment";
import { RpcFailure } from "../state/environment";
import { useEnvironments } from "./context";

/**
 * Runs one read RPC against every connected environment and renders the result, the daemon's
 * "not built yet" answer, or the error. Settings pages for daemon-side resources share it, since
 * accounts and MCP sign-ins are per daemon (SPEC §0, honest limits).
 */
export function PerEnvironment<T extends RpcOk["type"]>(props: {
  rpc: Rpc;
  expect: T;
  children: (result: Extract<RpcOk, { type: T }>, env: Environment) => JSX.Element;
}) {
  const envs = useEnvironments();
  return (
    <Show when={envs.list().length > 0} fallback={<p class="muted">Connect an environment to manage this.</p>}>
      <For each={envs.list()}>
        {(env) => {
          const [res] = createResource(
            () => (env.state() === "connected" ? env : null),
            (e) => e.call(props.rpc, { quiet: true }),
          );
          return (
            <section class="card">
              <h2 class="card-title">{env.label}</h2>
              <Switch>
                <Match when={env.state() !== "connected"}>
                  <p class="muted">{env.state()}</p>
                </Match>
                <Match when={res.loading}>
                  <p class="muted">Loading…</p>
                </Match>
                <Match when={res.error as unknown}>
                  {(err) => {
                    const e = err() as Error;
                    return (
                      <p class="muted">
                        {e instanceof RpcFailure && e.error.code === "unimplemented" ? "This daemon does not support it yet." : e.message}
                      </p>
                    );
                  }}
                </Match>
                <Match when={res()?.type === props.expect ? (res() as Extract<RpcOk, { type: T }>) : undefined}>
                  {(r) => props.children(r(), env)}
                </Match>
              </Switch>
            </section>
          );
        }}
      </For>
    </Show>
  );
}
