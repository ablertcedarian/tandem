import { useNavigate } from "@solidjs/router";
import { createSignal, Show } from "solid-js";
import { createThread } from "../../shell/actions";
import { threadPath, useEnvironments } from "../../shell/context";
import { registerPanel } from "../../shell/extensions";
import { isPhone } from "../../shell/layout";
import { Button, Kbd, Select, TextArea, toast } from "../../ui";
import { lastEnv, pickEnv, rememberEnv } from "./model";

/**
 * The home screen's composer: type and press Enter to start a thread on the machine last used
 * (box, usually), with the default harness, model and mode for new threads.
 */
function StartThread() {
  const envs = useEnvironments();
  const navigate = useNavigate();
  const live = () => envs.list().filter((e) => e.state() === "connected");
  const [chosen, setChosen] = createSignal<string | null>(lastEnv());
  const env = () => pickEnv(envs.list().map((e) => ({ id: e.id, connected: e.state() === "connected", env: e })), chosen())?.env ?? null;
  const [text, setText] = createSignal("");
  const [busy, setBusy] = createSignal(false);
  // Focus once the box exists (it appears when a machine connects), unless the user is
  // already typing somewhere else.
  const mounted = (el: HTMLTextAreaElement) => {
    setTimeout(() => {
      const a = document.activeElement;
      if (!isPhone() && (!a || a === document.body)) el.focus({ preventScroll: true });
    });
  };

  const start = async () => {
    const e = env();
    const body = text().trim();
    if (!e || busy()) return;
    setBusy(true);
    try {
      const id = await createThread(e, null);
      if (!id) return;
      if (body) {
        await e.call({ type: "turn.send", thread_id: id, input: { text: body, attachments: [] } });
        setText("");
      }
      navigate(threadPath(e.id, id));
    } catch (err) {
      toast(`Could not send: ${(err as Error).message}`, "warning");
    } finally {
      setBusy(false);
    }
  };

  return (
    <Show when={live().length > 0}>
      <form
        class="start-thread composer"
        aria-label="Start a thread"
        onSubmit={(ev) => {
          ev.preventDefault();
          void start();
        }}
      >
        <TextArea
          ref={mounted}
          rows={3}
          placeholder={`Ask anything — starts a thread on ${env()?.label ?? "…"}`}
          value={text()}
          disabled={busy()}
          onInput={(ev) => setText(ev.currentTarget.value)}
          onKeyDown={(ev) => {
            if (ev.key === "Enter" && !ev.shiftKey && !ev.isComposing) {
              ev.preventDefault();
              void start();
            }
          }}
        />
        <div class="row start-thread-bar">
          <Show when={live().length > 1}>
            <Select
              label="Machine"
              compact
              value={env()?.id ?? ""}
              options={live().map((e) => ({ value: e.id, label: e.label }))}
              onChange={(id) => {
                setChosen(id);
                rememberEnv(id);
              }}
            />
          </Show>
          <Show when={live().length === 1}>
            <span class="muted small">on {env()?.label}</span>
          </Show>
          <span class="muted small">
            <Kbd keys={["Enter"]} /> start · <Kbd keys={["Shift", "Enter"]} /> new line
          </span>
          <Button type="submit" variant="primary" size="sm" disabled={busy()}>
            Start
          </Button>
        </div>
      </form>
    </Show>
  );
}

export function register(): void {
  registerPanel({ id: "start-thread", slot: "home", title: "Start a thread", order: -10, component: StartThread });
}
