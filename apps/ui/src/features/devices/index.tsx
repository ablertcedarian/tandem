import { A } from "@solidjs/router";
import { createResource, createSignal, For, onCleanup, Show } from "solid-js";
import type { DeviceRecord, EnrollState, PairingOffer, PairingRequest } from "../../gen/proto";
import { useEnvironments } from "../../shell/context";
import { registerPanel, registerSettingsPage } from "../../shell/extensions";
import type { Environment } from "../../state/environment";
import { RpcFailure } from "../../state/environment";
import { displayName, isOwnerPrincipal } from "../../state/roles";
import { Button, Dialog, Input, toast } from "../../ui";
import { ago, KIND_LABEL, normalizeSas, SAS_LENGTH, sortDevices, upsertDevice } from "./model";
import { needsRoute, RouteSetup } from "../share/route-setup";
import { QrCode } from "./qr";
import { linkRoutesOf, remoteUsable } from "../network/model";
import { webJoinLink } from "../join/links";
import { RouteList } from "../network/routes";

/**
 * Devices (SPEC §10.2, owner side): pair a phone or another own device with a QR code or link
 * (single-use secret, 10 minutes), confirm it by typing the code the new device shows (one try),
 * and list, rename or revoke enrolled devices, member devices and guest keys. The SAS prompt
 * appears on every trusted window, whichever page is open.
 */

function message(e: unknown): string {
  if (e instanceof RpcFailure && e.error.code === "unimplemented") return "This daemon does not support devices yet.";
  return e instanceof Error ? e.message : String(e);
}

const owner = (env: Environment) => isOwnerPrincipal(env.welcome()?.principal);

function useNow(ms: number) {
  const [now, setNow] = createSignal(Date.now());
  const h = setInterval(() => setNow(Date.now()), ms);
  onCleanup(() => clearInterval(h));
  return now;
}

function countdown(untilMs: number, now: number): string {
  const s = Math.max(0, Math.ceil((untilMs - now) / 1000));
  return `${Math.floor(s / 60)}:${String(s % 60).padStart(2, "0")}`;
}

const RESOLVED: Partial<Record<EnrollState, string>> = {
  admitted: "Paired. The device is enrolled and reconnects on its own.",
  refused: "Refused: the code did not match, so the pairing was cancelled. Start again if it was yours.",
  expired: "The pairing link expired. Start again.",
};

function PairDevice(props: { env: Environment }) {
  const env = props.env;
  const now = useNow(1000);
  const [offer, setOffer] = createSignal<PairingOffer | null>(null);
  const [nameHint, setNameHint] = createSignal("");
  const [waiting, setWaiting] = createSignal<PairingRequest | null>(null);
  const [result, setResult] = createSignal<string | null>(null);
  const [needsRelay, setNeedsRelay] = createSignal(false);
  // Where a phone's browser opens the web app this daemon serves (`network.web.*`): the QR
  // then opens it straight from the camera, no app install needed.
  const [webApp, setWebApp] = createSignal<string | null>(null);
  const off = env.onShellChange((c) => {
    const o = offer();
    if (!o) return;
    if (c.type === "pairing_pending" && c.request.pairing_id === o.pairing_id) setWaiting(c.request);
    if (c.type === "pairing_resolved" && c.pairing_id === o.pairing_id) {
      setResult(RESOLVED[c.state] ?? c.state);
      setOffer(null);
      setWaiting(null);
    }
  });
  onCleanup(off);
  const start = async () => {
    setResult(null);
    try {
      const r = await env.call({ type: "pairing.start", name_hint: nameHint().trim() || null }, { quiet: true });
      if (r.type === "pairing_offer") setOffer(r.offer);
      const n = await env.call({ type: "network.status" }, { quiet: true }).catch(() => null);
      setWebApp(n?.type === "network" ? (n.status.web?.[0] ?? null) : null);
    } catch (e) {
      if (needsRoute(e)) setNeedsRelay(true);
      else toast(message(e), "error");
    }
  };
  const cancel = async () => {
    const o = offer();
    setOffer(null);
    setWaiting(null);
    if (o) await env.call({ type: "pairing.cancel", pairing_id: o.pairing_id }, { quiet: true }).catch(() => {});
  };
  const shown = (link: string) => {
    const w = webApp();
    return (w && webJoinLink(w, link)) || link;
  };
  const expired = () => {
    const o = offer();
    return !!o && o.expires_ms <= now();
  };
  return (
    <div class="pair-device">
      <Show when={needsRelay()}>
        <RouteSetup
          env={env}
          what="New devices"
          onReady={() => {
            setNeedsRelay(false);
            void start();
          }}
        />
      </Show>
      <Show
        when={offer()}
        fallback={
          <div class="row">
            <Input label="Device name (optional)" placeholder="Alex's iPhone" value={nameHint()} onInput={(e) => setNameHint(e.currentTarget.value)} />
            <Button variant="primary" size="sm" disabled={needsRelay()} onClick={() => void start()} data-testid="pair-start">
              Pair a device
            </Button>
          </div>
        }
      >
        {(o) => (
          <div class="pairing-offer" data-testid="pairing-offer">
            <Show
              when={!expired()}
              fallback={
                <p class="warning small">
                  This link expired.{" "}
                  <Button size="sm" variant="secondary" onClick={() => void start()}>
                    New link
                  </Button>
                </p>
              }
            >
              <QrCode
                text={shown(o().link)}
                size={288}
                label={webApp() ? "Pairing QR code: scan it with the phone's camera" : "Pairing QR code: scan it with the tandem app on the new device"}
              />
              <div class="pairing-side">
                <p class="small">
                  {webApp()
                    ? "Scan this with the phone's camera: it opens tandem in the browser and pairs. Add it to the home screen to keep it. "
                    : "Scan this with the tandem app on the new device, or open the link there. "}
                  It works once and expires in <strong data-testid="pairing-countdown">{countdown(o().expires_ms, now())}</strong>.
                </p>
                <textarea class="input mono" readonly rows={4} aria-label="Pairing link" value={shown(o().link)} onFocus={(e) => e.currentTarget.select()} data-testid="pairing-link" />
                <p class="small">The code carries these routes; the new device tries them in order:</p>
                <RouteList routes={linkRoutesOf(o().link)} daemonId={env.welcome()?.daemon_id} testid="pairing-routes" />
                <Show when={!remoteUsable(linkRoutesOf(o().link))}>
                  <p class="warning small" data-testid="pairing-local-only">
                    Only this machine can use it. For a phone, turn on Tailscale or LAN under <A href="/settings/network">Settings › Network access</A>.
                  </p>
                </Show>
                <p class="muted small">
                  {waiting()
                    ? `“${displayName(waiting()!.device.name)}” connected: type the code it shows to finish.`
                    : "Then the device shows a 6-character code; you type it here to confirm it is yours."}
                </p>
                <Button size="sm" variant="ghost" onClick={() => void cancel()}>
                  Cancel
                </Button>
              </div>
            </Show>
          </div>
        )}
      </Show>
      <Show when={result()}>
        <p class="small" role="status" data-testid="pairing-result">
          {result()}
        </p>
      </Show>
    </div>
  );
}

function DeviceRow(props: { env: Environment; device: DeviceRecord; now: number }) {
  const d = () => props.device;
  const [renaming, setRenaming] = createSignal(false);
  const [name, setName] = createSignal("");
  const [confirmRevoke, setConfirmRevoke] = createSignal(false);
  const rename = async () => {
    try {
      await props.env.call({ type: "device.rename", device_id: d().device_id, name: name().trim() });
      setRenaming(false);
    } catch (e) {
      toast(message(e), "error");
    }
  };
  const revoke = async () => {
    setConfirmRevoke(false);
    try {
      await props.env.call({ type: "device.revoke", device_id: d().device_id });
      toast(`Revoked ${displayName(d().info.name)}: its connections were closed.`, "success");
    } catch (e) {
      toast(message(e), "error");
    }
  };
  return (
    <li class="device" data-device={displayName(d().info.name)}>
      <div class="row">
        <span class={`dot dot-${d().online ? "connected" : "offline"}`} title={d().online ? "online" : "offline"} />
        <Show
          when={renaming()}
          fallback={
            <bdi class="device-name">
              <strong>{displayName(d().info.name)}</strong>
            </bdi>
          }
        >
          <input class="input input-sm" aria-label="Device name" value={name()} onInput={(e) => setName(e.currentTarget.value)} />
          <Button size="sm" variant="primary" disabled={!name().trim()} onClick={() => void rename()}>
            Save
          </Button>
        </Show>
        <span class="badge">{KIND_LABEL[d().principal.kind] ?? d().principal.kind}</span>
        <span class="muted small">
          {d().info.platform} · key <code>{d().key_fingerprint}</code> · seen {ago(d().last_seen_ms, props.now)}
          {d().expires_ms ? ` · ends ${new Date(d().expires_ms!).toLocaleString()}` : ""}
        </span>
        <Show when={!renaming()}>
          <Button
            size="sm"
            variant="ghost"
            onClick={() => {
              setName(d().info.name);
              setRenaming(true);
            }}
          >
            Rename
          </Button>
        </Show>
        <Show
          when={confirmRevoke()}
          fallback={
            <Button size="sm" variant="danger" onClick={() => setConfirmRevoke(true)}>
              Revoke
            </Button>
          }
        >
          <Button size="sm" variant="danger" onClick={() => void revoke()}>
            Revoke now
          </Button>
          <Button size="sm" variant="ghost" onClick={() => setConfirmRevoke(false)}>
            Keep
          </Button>
        </Show>
      </div>
      <Show when={d().principal.kind !== "owner_device" && displayName(d().principal.name) !== displayName(d().info.name)}>
        <p class="muted small">
          <bdi>{displayName(d().principal.name)}</bdi>
        </p>
      </Show>
    </li>
  );
}

function DeviceList(props: { env: Environment }) {
  const env = props.env;
  const now = useNow(30_000);
  const [list, setList] = createSignal<DeviceRecord[]>([]);
  createResource(
    () => (env.state() === "connected" ? 1 : false),
    () =>
      env
        .call({ type: "device.list" }, { quiet: true })
        .then((r) => {
          if (r.type === "devices") setList(sortDevices(r.devices));
        })
        .catch((e) => toast(message(e), "error")),
  );
  const off = env.onShellChange((c) => {
    if (c.type === "device_upsert") setList((l) => upsertDevice(l, c.device));
    if (c.type === "device_removed") setList((l) => l.filter((d) => d.device_id !== c.device_id));
  });
  onCleanup(off);
  return (
    <ul class="plain-list devices" data-testid="devices">
      <For each={list()} fallback={<li class="muted small">No devices yet.</li>}>
        {(d) => <DeviceRow env={env} device={d} now={now()} />}
      </For>
    </ul>
  );
}

function DevicesPage() {
  const envs = useEnvironments();
  const owned = () => envs.list().filter(owner);
  return (
    <Show when={owned().length > 0} fallback={<p class="muted">Connect to a daemon you own to pair devices.</p>}>
      <For each={owned()}>
        {(env) => (
          <section class="env-section">
            <h2>{env.label}</h2>
            <PairDevice env={env} />
            <h3>Enrolled</h3>
            <DeviceList env={env} />
          </section>
        )}
      </For>
    </Show>
  );
}

/** The SAS confirmation (SPEC §10.2): the owner types the code the new device shows. One try. */
function PairingPrompt(props: { env: Environment }) {
  const env = props.env;
  const [queue, setQueue] = createSignal<PairingRequest[]>([]);
  const [code, setCode] = createSignal("");
  const [busy, setBusy] = createSignal(false);
  const off = env.onShellChange((c) => {
    if (c.type === "pairing_pending") setQueue((q) => [...q.filter((r) => r.pairing_id !== c.request.pairing_id), c.request]);
    if (c.type === "pairing_resolved") {
      setQueue((q) => q.filter((r) => r.pairing_id !== c.pairing_id));
      if (c.state === "admitted") toast("Device paired", "success");
      if (c.state === "refused") toast("Pairing refused: the code did not match", "warning");
    }
  });
  onCleanup(off);
  const first = () => queue()[0] ?? null;
  const done = (id: string) => {
    setQueue((q) => q.filter((r) => r.pairing_id !== id));
    setCode("");
  };
  const confirm = async (r: PairingRequest) => {
    const sas = normalizeSas(code());
    if (!sas) return;
    setBusy(true);
    try {
      await env.call({ type: "pairing.confirm", pairing_id: r.pairing_id, sas });
    } catch (e) {
      toast(message(e), "error");
    } finally {
      setBusy(false);
      done(r.pairing_id);
    }
  };
  const reject = async (r: PairingRequest) => {
    done(r.pairing_id);
    await env.call({ type: "pairing.cancel", pairing_id: r.pairing_id }, { quiet: true }).catch(() => {});
  };
  return (
    <Show when={first()} keyed>
      {(r) => (
        <Dialog
          open
          onClose={() => void reject(r)}
          title="Confirm the new device"
          footer={
            <>
              <Button variant="ghost" disabled={busy()} onClick={() => void reject(r)}>
                Not mine
              </Button>
              <Button variant="primary" disabled={busy() || !normalizeSas(code())} onClick={() => void confirm(r)} data-testid="sas-confirm">
                Confirm
              </Button>
            </>
          }
        >
          <form
            class="form sas"
            data-testid="sas-prompt"
            onSubmit={(e) => {
              e.preventDefault();
              void confirm(r);
            }}
          >
            <p>
              <strong>
                <bdi>{displayName(r.device.name)}</bdi>
              </strong>{" "}
              ({r.device.platform}) wants to become one of your devices on {env.label}. It gets full access, like this window.
            </p>
            <p class="small">
              Type the {SAS_LENGTH}-character code shown on that device. You get one try: a wrong code cancels the pairing. Key <code>{r.key_fingerprint}</code>.
            </p>
            <input
              class="input sas-input mono"
              aria-label="Code shown on the new device"
              autocomplete="off"
              spellcheck={false}
              maxLength={SAS_LENGTH + 2}
              value={code()}
              onInput={(e) => setCode(e.currentTarget.value)}
              data-testid="sas-input"
            />
          </form>
        </Dialog>
      )}
    </Show>
  );
}

function PairingPrompts() {
  const envs = useEnvironments();
  return (
    <For each={envs.list()}>
      {(env) => (
        <Show when={owner(env)}>
          <PairingPrompt env={env} />
        </Show>
      )}
    </For>
  );
}

export function register(): void {
  registerSettingsPage({ id: "devices", title: "Devices", scope: "daemon", order: 40, component: DevicesPage });
  registerPanel({ id: "pairing-prompts", slot: "sidebar", title: "Pairing", order: 0, component: PairingPrompts });
}
