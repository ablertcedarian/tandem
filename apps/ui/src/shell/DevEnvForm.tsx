import { createSignal } from "solid-js";
import { loadDevConfigs, newDevConfig, saveDevConfigs } from "../state/environments";
import { Button, Input, toast } from "../ui";
import { useEnvironments } from "./context";

/** Adds a daemon reachable over the dev WebSocket (`tandemd serve --dev-ws <port>`). */
export function DevEnvForm(props: { onAdded?: (envId: string) => void }) {
  const envs = useEnvironments();
  const [url, setUrl] = createSignal("ws://127.0.0.1:7777");
  const [token, setToken] = createSignal("");
  const [label, setLabel] = createSignal("");
  const submit = (e: SubmitEvent) => {
    e.preventDefault();
    let cfg;
    try {
      const u = new URL(url());
      if (u.protocol !== "ws:" && u.protocol !== "wss:") throw new Error("use a ws:// or wss:// URL");
      cfg = newDevConfig(u.toString(), token().trim(), label());
    } catch (err) {
      toast(`Invalid URL: ${(err as Error).message}`, "warning");
      return;
    }
    saveDevConfigs([...loadDevConfigs(), cfg]);
    envs.addDev(cfg);
    setToken("");
    props.onAdded?.(cfg.id);
  };
  return (
    <form class="form" onSubmit={submit}>
      <Input label="Daemon URL" value={url()} onInput={(e) => setUrl(e.currentTarget.value)} required />
      <Input
        label="Token"
        type="password"
        autocomplete="off"
        hint="In <home>/run/dev-ws.json, written when the dev transport starts."
        value={token()}
        onInput={(e) => setToken(e.currentTarget.value)}
      />
      <Input label="Name" placeholder="devbox" value={label()} onInput={(e) => setLabel(e.currentTarget.value)} />
      <Button type="submit" variant="primary">
        Connect
      </Button>
    </form>
  );
}
