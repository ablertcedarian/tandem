import { Show } from "solid-js";
import type { AccountInfo, Effort, HarnessInfo, HarnessRef, InteractionMode, ModelInfo, RuntimeMode, Selection } from "../../gen/proto";
import { registerPanel, type ThreadContext } from "../../shell/extensions";
import type { Environment } from "../../state/environment";
import { RpcFailure } from "../../state/environment";
import { Meter, Select, type SelectOption, toast, useShortcut } from "../../ui";
import { contextFraction, defaultAccountId, formatTokens, harnessKey, harnessLabel, MODE_LABEL, parseHarnessKey } from "./model";

export { contextFraction, defaultAccountId, harnessKey, harnessLabel, LEGACY_ACCOUNT0_ID, MODE_LABEL, parseHarnessKey } from "./model";

const EFFORTS: Effort[] = ["minimal", "low", "medium", "high", "xhigh", "max"];

async function quiet<T>(env: Environment, fn: () => Promise<T>, fallback: T): Promise<T> {
  try {
    return await fn();
  } catch (e) {
    if (!(e instanceof RpcFailure && e.error.code === "unimplemented")) console.warn(`[${env.label}]`, e);
    return fallback;
  }
}

/**
 * Harness, account, model, effort, mode and plan pickers plus the context meter (SPEC §12,
 * R6 §3.17). Selection is thread state on the daemon (R6 pitfall #18762), so every change is an
 * RPC and the pickers render whatever the daemon broadcasts back.
 */
function SelectionBar(props: Partial<ThreadContext>) {
  const env = () => props.env!;
  const thread = () => env().thread(props.threadId!);
  const sel = () => thread().summary()?.selection;
  const running = () => thread().activeRun() !== null;

  // Shared, cached lists: a thread switch draws the pickers at once instead of waiting on
  // harness.list, account.list and then model.list (over SSH, a round trip each).
  const harnesses = () =>
    env().cached("harness.list", () =>
      quiet(env(), async () => {
        const ok = await env().call({ type: "harness.list" }, { quiet: true });
        return ok.type === "harnesses" ? ok.harnesses : [];
      }, [] as HarnessInfo[]),
    );
  const accounts = () =>
    env().cached("account.list", () =>
      quiet(env(), async () => {
        const ok = await env().call({ type: "account.list" }, { quiet: true });
        return ok.type === "accounts" ? ok.accounts : [];
      }, [] as AccountInfo[]),
    );
  const defaultAccount = () => defaultAccountId(accounts(), sel()?.harness);
  const models = () => {
    const s = sel();
    // Wait for account.list so the first model.list already carries the right default id.
    const list = accounts();
    if (!s || list === undefined) return undefined;
    const harness = s.harness;
    const account = s.account_id ?? defaultAccount();
    return env().cached(`model.list:${harnessKey(harness)}:${account ?? ""}`, () =>
      quiet(env(), async () => {
        const ok = await env().call({ type: "model.list", account_id: account, harness }, { quiet: true });
        return ok.type === "models" ? ok.models : [];
      }, [] as ModelInfo[]),
    );
  };

  const info = () => harnesses()?.find((h) => harnessKey(h.harness) === harnessKey(sel()?.harness));
  const caps = () => new Set(info()?.caps ?? []);
  const currentModel = () => models()?.find((m) => m.id === sel()?.model);

  const call = async (rpc: Parameters<Environment["call"]>[0], what: string) => {
    try {
      await env().call(rpc, { quiet: true });
    } catch (e) {
      toast(`${what}: ${(e as Error).message}`, "warning");
    }
  };
  const tid = () => props.threadId!;

  const harnessOptions = (): SelectOption<string>[] => {
    const list = harnesses() ?? [];
    const opts = list.map((h) => ({
      value: harnessKey(h.harness),
      label: harnessLabel(h.harness) + (h.installed ? "" : " (not installed)"),
      disabled: !h.installed,
    }));
    const cur = sel()?.harness;
    if (cur && !opts.some((o) => o.value === harnessKey(cur))) opts.unshift({ value: harnessKey(cur), label: harnessLabel(cur), disabled: false });
    return opts;
  };
  const accountOptions = (): SelectOption<string>[] => {
    const h = sel()?.harness;
    const list = (accounts() ?? []).filter((a) => harnessKey(a.harness) === harnessKey(h));
    return [{ value: defaultAccount(), label: "Default account" }, ...list.filter((a) => !a.is_default).map((a) => ({ value: a.account_id, label: a.label }))];
  };
  const modelOptions = (): SelectOption<string>[] => {
    const list = models() ?? [];
    const opts: SelectOption<string>[] = [{ value: "", label: "Harness default" }, ...list.map((m) => ({ value: m.id, label: m.label }))];
    const cur = sel()?.model;
    if (cur && !list.some((m) => m.id === cur)) opts.push({ value: cur, label: cur });
    return opts;
  };
  const effortOptions = (): SelectOption<string>[] => {
    const allowed = currentModel()?.efforts?.length ? currentModel()!.efforts! : EFFORTS;
    return [{ value: "", label: "Default effort" }, ...allowed.map((e) => ({ value: e, label: e }))];
  };
  const modeOptions = (): SelectOption<RuntimeMode>[] =>
    (Object.keys(MODE_LABEL) as RuntimeMode[]).map((m) => ({ value: m, label: MODE_LABEL[m] }));

  useShortcut({ key: "m", mod: true, shift: true }, () => document.querySelector<HTMLSelectElement>(".selection-model select")?.focus());
  useShortcut({ key: "e", mod: true, shift: true }, () => document.querySelector<HTMLSelectElement>(".selection-effort select")?.focus());

  const ctx = () => contextFraction(thread().usage());

  return (
    <Show when={sel()}>
      {(s) => (
        <div class="selection-bar" role="toolbar" aria-label="Thread selection">
          <Select
            compact
            class="selection-harness"
            label="Harness"
            title={running() ? "Harness changes between turns" : "Harness"}
            value={harnessKey(s().harness)}
            options={harnessOptions()}
            disabled={running()}
            onChange={(v) => call({ type: "selection.harness", thread_id: tid(), harness: parseHarnessKey(v) }, "Harness")}
          />
          <Show when={accountOptions().length > 1}>
            <Select
              compact
              class="selection-account"
              label="Account"
              value={s().account_id ?? defaultAccount()}
              options={accountOptions()}
              disabled={running()}
              onChange={(v) => call({ type: "selection.account", thread_id: tid(), account_id: v }, "Account")}
            />
          </Show>
          <Select
            compact
            class="selection-model"
            label="Model"
            value={s().model ?? ""}
            options={modelOptions()}
            onChange={(v) => v && call({ type: "selection.model", thread_id: tid(), model: v }, "Model")}
          />
          <Show when={caps().has("effort") || (currentModel()?.efforts?.length ?? 0) > 0}>
            <Select
              compact
              class="selection-effort"
              label="Effort"
              value={s().effort ?? ""}
              options={effortOptions()}
              onChange={(v) => call({ type: "selection.effort", thread_id: tid(), effort: (v || null) as Effort | null }, "Effort")}
            />
          </Show>
          <Select
            compact
            class="selection-mode"
            label="Permission mode"
            value={s().mode}
            options={modeOptions()}
            onChange={(v) => call({ type: "selection.mode", thread_id: tid(), mode: v }, "Mode")}
          />
          <Show when={caps().has("plan_mode")}>
            <label class="toggle" title="Plan first, then ask before editing">
              <input
                type="checkbox"
                checked={(s().interaction ?? "default") === "plan"}
                onChange={(e) =>
                  call(
                    { type: "selection.interaction", thread_id: tid(), interaction: (e.currentTarget.checked ? "plan" : "default") as InteractionMode },
                    "Plan mode",
                  )
                }
              />
              Plan
            </label>
          </Show>
          <span class="spacer" />
          <Show when={ctx()} fallback={<span class="muted small context-unknown" title="Context use appears after the first turn">ctx —</span>}>
            {(f) => (
              <span class="context" data-testid="context-meter">
                <span class="muted small">ctx</span>
                <Meter
                  value={f().fraction}
                  label="Context window used"
                  title={`${formatTokens(f().used)} of ${formatTokens(f().window)} tokens in context`}
                />
              </span>
            )}
          </Show>
        </div>
      )}
    </Show>
  );
}

export type { Selection, HarnessRef };

export function register(): void {
  registerPanel({ id: "selection", slot: "thread-footer", title: "Selection", order: 20, component: SelectionBar });
}
