import { A } from "@solidjs/router";
import { createResource, createSignal, For, onMount, Show } from "solid-js";
import { useEnvironments } from "../../shell/context";
import { registerPanel } from "../../shell/extensions";
import { answerPrompt, enableLocalDaemon, isTauri, type PromptView, sshHosts, subscribePrompts, tauriApi } from "../../protocol/tauri";
import { addDesktopEnvironment, findSshConfig, loadDesktopConfigs, newLocalConfig, newSshConfig, removeDesktopConfig, saveDesktopConfigs } from "../../state/environments";
import { describeProgress, progressOf, recordProgress } from "../../state/sshprogress";
import { Button, Dialog, Input, toast } from "../../ui";
import { answerFor, canAccept, enqueuePrompt, hostKeyCheck, promptTitle, removePrompt } from "./model";

/**
 * SSH askpass dialogs (SPEC §9). The prompt text comes from the remote and is rendered as plain
 * text under the host alias we registered for the connection; host keys get a compare dialog
 * and are never accepted without the user pressing Accept.
 */
function SshPrompts() {
  const [queue, setQueue] = createSignal<PromptView[]>([]);
  const [typed, setTyped] = createSignal("");
  const [pasted, setPasted] = createSignal("");
  const [remember, setRemember] = createSignal(false);
  onMount(() => {
    void tauriApi().then((api) =>
      subscribePrompts(
        api,
        (p) => setQueue((q) => enqueuePrompt(q, p)),
        (id) => {
          if (current()?.id === id) {
            setTyped("");
            setPasted("");
            setRemember(false);
          }
          setQueue((q) => removePrompt(q, id));
        },
      ),
    );
  });
  const current = () => queue()[0];
  const respond = async (action: "accept" | "cancel") => {
    const p = current();
    if (!p) return;
    if (action === "accept" && !canAccept(p, pasted())) return;
    const answer = answerFor(p, action, typed(), remember());
    setTyped("");
    setPasted("");
    setRemember(false);
    setQueue((q) => removePrompt(q, p.id));
    try {
      await answerPrompt(await tauriApi(), p.id, answer);
    } catch (e) {
      toast(`Could not answer the ssh prompt: ${(e as Error).message ?? String(e)}`, "error");
    }
  };
  return (
    <Show when={current()} keyed>
      {(p) => (
        <Dialog
          open
          title={promptTitle(p)}
          onClose={() => void respond("cancel")}
          footer={
            <>
              <Show when={p.kind.type !== "notice"}>
                <Button variant="ghost" onClick={() => void respond("cancel")}>
                  {p.kind.type === "host_key" ? "Reject" : p.kind.type === "confirm" ? "No" : "Cancel"}
                </Button>
              </Show>
              <Button
                variant="primary"
                onClick={() => void respond("accept")}
                disabled={!canAccept(p, pasted())}
                data-testid="ssh-prompt-ok"
              >
                {{ host_key: "Trust this key", confirm: "Yes", notice: "OK" }[p.kind.type as string] ?? "Continue"}
              </Button>
            </>
          }
        >
          <form
            class="form ssh-prompt"
            onSubmit={(e) => {
              e.preventDefault();
              if (p.kind.type !== "host_key" && p.kind.type !== "notice") void respond("accept");
            }}
          >
            <p class="muted small">
              From <strong>{p.host}</strong> (text below is shown exactly as the server sent it):
            </p>
            <pre class="ssh-prompt-text">{p.text}</pre>
            <Show
              when={p.kind.type === "host_key" ? p.kind : null}
              keyed
              fallback={
                <Show when={p.kind.type !== "confirm" && p.kind.type !== "notice"}>
                  <Input
                    label={p.kind.type === "other" ? "Answer" : "Secret"}
                    type="password"
                    autocomplete="off"
                    autofocus
                    value={typed()}
                    onInput={(e) => setTyped(e.currentTarget.value)}
                  />
                  <Show when={p.rememberable}>
                    <label class="row small">
                      <input type="checkbox" checked={remember()} onChange={(e) => setRemember(e.currentTarget.checked)} />
                      Remember this password in Keychain for {p.host}
                    </label>
                  </Show>
                </Show>
              }
            >
              {(hk) => (
                <>
                  <p>
                    {hk.key_type ?? "Host"} key fingerprint: <code class="fingerprint">{hk.fingerprint ?? "unknown"}</code>
                  </p>
                  <Input
                    label="Expected fingerprint (from your admin or the machine's console)"
                    placeholder="SHA256:…"
                    value={pasted()}
                    onInput={(e) => setPasted(e.currentTarget.value)}
                  />
                  <p class={`small fingerprint-${hostKeyCheck(p, pasted())}`} role="status">
                    {{ unchecked: "Compare before trusting: anyone between you and the machine could present their own key.", match: "Matches.", mismatch: "Does NOT match. Do not trust this key." }[hostKeyCheck(p, pasted())]}
                  </p>
                </>
              )}
            </Show>
          </form>
        </Dialog>
      )}
    </Show>
  );
}

/** "Add machine": pick an alias from ~/.ssh/config (or type one), then connect. */
export function AddMachine() {
  const envs = useEnvironments();
  const [hosts] = createResource(async () => sshHosts(await tauriApi()).catch(() => [] as string[]));
  const [alias, setAlias] = createSignal("");
  // Machines added here that have not connected yet: their connect can be cancelled (SPEC §9:
  // the 60 s deadline has a cancel button), which also forgets them.
  const [adding, setAdding] = createSignal<ReadonlySet<string>>(new Set());
  const add = (a: string) => {
    const name = a.trim();
    if (!name || name.startsWith("-") || /\s/.test(name)) return toast("Enter an ssh host alias", "warning");
    const existing = findSshConfig(name);
    if (existing) {
      setAlias("");
      return toast(`${existing.label} is already added`, "info");
    }
    const cfg = newSshConfig(name);
    saveDesktopConfigs([...loadDesktopConfigs(), cfg]);
    addDesktopEnvironment(envs, cfg, recordProgress);
    setAdding((s) => new Set(s).add(cfg.id));
    setAlias("");
  };
  const cancel = (id: string) => {
    // Disconnecting aborts the shell's connect task, which kills its ssh child.
    envs.remove(id);
    removeDesktopConfig(id);
    setAdding((s) => {
      const n = new Set(s);
      n.delete(id);
      return n;
    });
  };
  const addLocal = async () => {
    const api = await tauriApi();
    // The app starts the daemon itself when macOS does not, so neither answer stops the connect:
    // the LaunchAgent only brings it back after a restart.
    try {
      if ((await enableLocalDaemon(api)) === "requires_approval") {
        toast("To keep agents available after you restart this Mac, allow tandem in System Settings > General > Login Items.", "info");
      }
    } catch (e) {
      console.warn("[local] the daemon will not start at login:", e);
    }
    if (loadDesktopConfigs().some((c) => c.target.kind === "local")) return;
    const cfg = newLocalConfig();
    saveDesktopConfigs([...loadDesktopConfigs(), cfg]);
    addDesktopEnvironment(envs, cfg, recordProgress);
  };
  return (
    <section class="card add-machine">
      <h2 class="card-title">Add machine</h2>
      <p class="muted small">Uses your ssh config, agent and ControlMaster; tandem installs its daemon on first connect.</p>
      <div class="row wrap">
        <For each={hosts() ?? []}>
          {(h) => (
            <Button size="sm" onClick={() => add(h)}>
              {h}
            </Button>
          )}
        </For>
      </div>
      <form
        class="form row"
        onSubmit={(e) => {
          e.preventDefault();
          add(alias());
        }}
      >
        <Input label="ssh host" placeholder="devbox" value={alias()} onInput={(e) => setAlias(e.currentTarget.value)} />
        <Button type="submit" variant="primary">
          Connect
        </Button>
      </form>
      <Button variant="ghost" onClick={() => void addLocal()}>
        This Mac (local daemon)
      </Button>
      <p class="muted small">
        No ssh? Turn on direct connections on that machine's daemon, create a pairing link there (Devices › Pair a device), and{" "}
        <A href="/join" data-testid="add-machine-pair">
          pair with its link
        </A>{" "}
        over your LAN or Tailscale.
      </p>
      <For each={envs.list().filter((e) => progressOf(e.id) || adding().has(e.id))}>
        {(e) => (
          <p class="small muted row" data-testid="add-machine-progress">
            <span>
              {e.label}: {progressOf(e.id) ? describeProgress(progressOf(e.id)!) : "Connecting"} ({e.state()})
            </span>
            <Show when={e.state() !== "connected" && e.lastError()}>
              <span class="error-text">{e.lastError()}</span>
            </Show>
            <Show when={adding().has(e.id) && e.state() !== "connected"}>
              <Button size="sm" variant="ghost" onClick={() => cancel(e.id)}>
                Cancel
              </Button>
            </Show>
          </p>
        )}
      </For>
    </section>
  );
}

export function register(): void {
  if (!isTauri()) return;
  registerPanel({ id: "ssh-prompts", slot: "sidebar", title: "SSH prompts", order: 0, component: SshPrompts });
  registerPanel({ id: "add-machine", slot: "home", title: "Add machine", order: 5, component: AddMachine });
}
