import { A, useLocation, useNavigate } from "@solidjs/router";
import { createMemo, createSignal, Match, onCleanup, onMount, Show, Switch } from "solid-js";
import type { Role } from "../../gen/proto";
import { newId } from "../../lib/ids";
import { isTauri, tauriApi } from "../../protocol/tauri";
import { environments } from "../../shell/context";
import { registerPanel, registerRoute } from "../../shell/extensions";
import { clientDevice, nativePhone } from "../../shell/layout";
import { Button, Dialog, Input, TextArea, toast } from "../../ui";
import { enrollmentStore, saveRelayConfig } from "./keystore";
import { appLinkFor, guestNameProblem, type JoinLink, LinkError, parseJoinLink } from "./links";
import { JoinFlow } from "./model";
import { addRelayEnvironment, relayAvailable, relayConnection } from "./relay";
import { ensureWasmTransport } from "./wasm";
import "./join.css";
import { RouteList } from "../network/routes";

export { cleanName, encodeJoinLink, guestNameProblem, parseJoinLink } from "./links";
export { JoinFlow, type JoinPhase } from "./model";
export { connectSavedRelayEnvironments, setRelaySessionFactory } from "./relay";

/**
 * Join another daemon by invite, or pair this device as one of the owner's own (SPEC §10.2,
 * `docs/M5-INTERFACES.md` §10 "Joining side"): paste or scan the link, connect over its best route (direct or relay)
 * as `Pending`, show the SAS (pairing) or wait for the owner (knock), then keep the enrollment
 * and reconnect with it. The owner side (QR, typing the SAS, admitting knocks) is the share and
 * devices features.
 */

/** Scans a QR code: the phone app's barcode scanner, or the browser's `BarcodeDetector`. */
async function scanNative(): Promise<string | null> {
  const api = await tauriApi();
  const r = await api.invoke<{ content?: string }>("plugin:barcode-scanner|scan", { windowed: false, formats: ["QR_CODE"] });
  return r?.content ?? null;
}

interface BarcodeDetectorLike {
  detect(source: CanvasImageSource): Promise<{ rawValue: string }[]>;
}

function webScanAvailable(): boolean {
  return typeof window !== "undefined" && "BarcodeDetector" in window && !!navigator.mediaDevices?.getUserMedia;
}

function WebScanner(props: { onResult: (text: string) => void; onClose: () => void }) {
  let video!: HTMLVideoElement;
  let stream: MediaStream | null = null;
  let timer: ReturnType<typeof setInterval> | null = null;
  const [error, setError] = createSignal<string | null>(null);
  onMount(async () => {
    try {
      stream = await navigator.mediaDevices.getUserMedia({ video: { facingMode: "environment" } });
      video.srcObject = stream;
      await video.play();
      const Detector = (window as unknown as { BarcodeDetector: new (o: { formats: string[] }) => BarcodeDetectorLike }).BarcodeDetector;
      const detector = new Detector({ formats: ["qr_code"] });
      timer = setInterval(() => {
        void detector.detect(video).then((codes) => {
          const hit = codes[0]?.rawValue;
          if (hit) props.onResult(hit);
        });
      }, 250);
    } catch (e) {
      setError((e as Error).message);
    }
  });
  onCleanup(() => {
    if (timer) clearInterval(timer);
    for (const t of stream?.getTracks() ?? []) t.stop();
  });
  return (
    <Dialog open onClose={props.onClose} title="Scan QR code">
      <Show when={!error()} fallback={<p class="error-text">{error()}</p>}>
        <video ref={video} class="join-video" muted playsinline />
      </Show>
    </Dialog>
  );
}

function canScan(): boolean {
  return !!nativePhone() || webScanAvailable();
}

/** The flow's progress: SAS while pairing, the knock while the owner decides, then done. */
function JoinProgress(props: { flow: JoinFlow; onDone: () => void; onRetry: () => void }) {
  const p = () => props.flow.phase();
  return (
    <section class="card join-progress" aria-live="polite" data-testid="join-progress" data-phase={p().kind}>
      <Switch>
        <Match when={p().kind === "connecting"}>
          <p>
            <span class="spinner" /> Connecting to <strong>{props.flow.link.n}</strong>…
          </p>
          <Show when={props.flow.connectionError()}>
            <p class="muted small">{props.flow.connectionError()} (retrying)</p>
          </Show>
        </Match>
        <Match when={p().kind === "awaiting_confirmation"}>
          <p>On a device you already use with this daemon, type this code:</p>
          <p class="join-sas" data-testid="join-sas" aria-label="Pairing code">
            {(p() as { sas: string | null }).sas ?? "……"}
          </p>
          <p class="muted small">The code proves this phone talks to your daemon and not to someone in between.</p>
        </Match>
        <Match when={p().kind === "awaiting_owner"}>
          <p>
            <span class="spinner" /> Waiting for the owner of <strong>{props.flow.link.n}</strong> to let you in…
          </p>
        </Match>
        <Match when={p().kind === "saving"}>
          <p>
            <span class="spinner" /> Admitted. Saving the key on this device…
          </p>
        </Match>
        <Match when={p().kind === "joined"}>
          <p>
            Joined <strong>{props.flow.link.n}</strong>.
          </p>
          <Button variant="primary" onClick={props.onDone}>
            Open
          </Button>
        </Match>
        <Match when={p().kind === "refused" || p().kind === "expired" || p().kind === "failed"}>
          <p class="error-text">{(p() as { message: string }).message}</p>
          <Button onClick={props.onRetry}>Try another link</Button>
        </Match>
      </Switch>
      <Show when={p().kind === "connecting" || p().kind === "awaiting_confirmation" || p().kind === "awaiting_owner"}>
        <Button variant="ghost" size="sm" onClick={() => props.flow.cancel()}>
          Cancel
        </Button>
      </Show>
    </section>
  );
}

function startFlow(link: JoinLink, name?: string, requestedRole?: Role | null): JoinFlow {
  const flow = new JoinFlow(
    link,
    {
      connection: (envId, l) => relayConnection(envId, l.d, l),
      enrollments: enrollmentStore(),
      saveConfig: saveRelayConfig,
      addEnrolled: (cfg) => void addRelayEnvironment(environments, cfg),
      device: clientDevice(name),
      newId: () => newId(),
    },
    { name, requestedRole },
  );
  flow.start();
  return flow;
}

/** `/join` (and the guest web's `/j#…`): paste/scan, then the progress screen. */
export function JoinPage(props: { initial?: string }) {
  const navigate = useNavigate();
  const [text, setText] = createSignal(props.initial ?? "");
  const [name, setName] = createSignal("");
  const [error, setError] = createSignal<string | null>(null);
  const [flow, setFlow] = createSignal<JoinFlow | null>(null);
  const [scanning, setScanning] = createSignal(false);
  onCleanup(() => flow()?.cancel());

  const parsed = (): JoinLink | null => {
    try {
      return text().trim() ? parseJoinLink(text()) : null;
    } catch {
      return null;
    }
  };

  const join = () => {
    setError(null);
    let link: JoinLink;
    try {
      link = parseJoinLink(text());
    } catch (e) {
      setError(e instanceof LinkError ? e.message : (e as Error).message);
      return;
    }
    if (link.kind === "invite") {
      const problem = guestNameProblem(name());
      if (problem) return setError(problem);
    }
    void ensureWasmTransport().then((ok) => {
      if (!ok) return setError("This build cannot reach remote daemons yet.");
      setFlow(startFlow(link, link.kind === "invite" ? name().trim() : undefined));
    });
  };

  const scan = async () => {
    setError(null);
    if (nativePhone()) {
      try {
        const got = await scanNative();
        if (got) setText(got);
      } catch (e) {
        setError(`Scan: ${(e as Error).message}`);
      }
    } else setScanning(true);
  };

  return (
    <div class="page join-page">
      <h1>Join or pair</h1>
      <Show
        when={flow()}
        keyed
        fallback={
          <form
            class="stack"
            onSubmit={(e) => {
              e.preventDefault();
              join();
            }}
          >
            <p class="muted">
              Paste an invite link someone sent you, or the pairing link your own daemon shows when you pair this device. The secret part after
              <code>#</code> never leaves this device except inside the encrypted session.
            </p>
            <label class="field-label" for="join-link">
              Link
            </label>
            <TextArea id="join-link" rows={3} value={text()} onInput={(e) => setText(e.currentTarget.value)} placeholder="https://…/j#…  or  tandem://pair#…" autocomplete="off" spellcheck={false} />
            <Show when={canScan()}>
              <Button type="button" onClick={() => void scan()}>
                Scan QR code
              </Button>
            </Show>
            <Show when={parsed()?.kind === "invite"}>
              <p class="small">
                <strong>{parsed()!.n}</strong> invited you{inviteRole(parsed()) !== "viewer" ? ` (asked role: ${inviteRole(parsed())}; the owner decides)` : ""}.
              </p>
              <Input label="Your name (shown to the owner)" value={name()} onInput={(e) => setName(e.currentTarget.value)} maxLength={64} autocomplete="nickname" />
            </Show>
            <Show when={parsed()?.kind === "pairing"}>
              <p class="small">
                Pair this device with <strong>{parsed()!.n}</strong> as one of your own.
              </p>
            </Show>
            <Show when={parsed()}>
              {(l) => (
                <>
                  <p class="muted small">Tried in this order:</p>
                  <RouteList routes={l().routes} testid="join-routes" />
                </>
              )}
            </Show>
            <Show when={error()}>
              <p class="error-text" role="alert">
                {error()}
              </p>
            </Show>
            <div>
              <Button variant="primary" type="submit" disabled={!text().trim()}>
                {parsed()?.kind === "pairing" ? "Pair" : "Join"}
              </Button>
            </div>
          </form>
        }
      >
        {(f) => (
          <JoinProgress
            flow={f}
            onDone={() => {
              const p = f.phase();
              navigate(p.kind === "joined" ? "/" : "/");
            }}
            onRetry={() => setFlow(null)}
          />
        )}
      </Show>
      <Show when={scanning()}>
        <WebScanner
          onResult={(t) => {
            setScanning(false);
            setText(t);
          }}
          onClose={() => setScanning(false)}
        />
      </Show>
    </div>
  );
}

function inviteRole(l: JoinLink | null): Role | null {
  return l?.kind === "invite" ? l.role : null;
}

/**
 * `/join`, or `/join#<fragment>` opened from a pairing or invite QR or a `tandem://` link: the
 * link fills itself in. A new fragment while the page is open (another link opened) starts over.
 */
function JoinRoute() {
  const location = useLocation();
  const fragment = createMemo(() => location.hash.replace(/^#/, ""));
  return (
    <Show when={{ f: fragment() }} keyed>
      {({ f }) => {
        // Keep the secret out of history and of anything that reads the address bar later.
        if (f && typeof window !== "undefined") window.history.replaceState(null, "", window.location.pathname);
        return <JoinPage initial={f ? appLinkFor(f) : ""} />;
      }}
    </Show>
  );
}

/**
 * Links the OS hands the native app (`tandem://pair#…`, `tandem://join#…`, a tapped QR or a link
 * in Messages): the shell keeps the last one until asked (`take_opened_link`) and pings the page
 * with `tandem:opened-link`, which opens it on the Join page.
 */
function OpenedLinks() {
  const navigate = useNavigate();
  const take = async () => {
    try {
      const api = await tauriApi();
      const link = await api.invoke<string | null>("take_opened_link");
      const hash = link?.indexOf("#") ?? -1;
      if (link && hash >= 0) navigate(`/join#${link.slice(hash + 1)}`);
    } catch (e) {
      toast(`Could not open the link: ${(e as Error)?.message ?? String(e)}`, "error");
    }
  };
  onMount(() => {
    void take();
    const on = () => void take();
    window.addEventListener("tandem:opened-link", on);
    onCleanup(() => window.removeEventListener("tandem:opened-link", on));
  });
  return null;
}

/** The guest web's invite landing page: the link's fragment is the invite. */
function GuestLanding() {
  const fragment = typeof window !== "undefined" ? window.location.hash.slice(1) : "";
  // Keep the secret out of history and of anything that reads the address bar later.
  if (fragment && typeof window !== "undefined") window.history.replaceState(null, "", window.location.pathname);
  return <JoinPage initial={fragment ? `${window.location.origin}/j#${fragment}` : ""} />;
}

function JoinCard() {
  return (
    <section class="card join-card">
      <h2 class="card-title">Join or pair</h2>
      <p class="muted small">Open someone's shared session from an invite link, or pair this device with your own daemon.</p>
      <A href="/join" class="btn btn-secondary btn-sm">
        Join with a link
      </A>
    </section>
  );
}

let cardRegistered = false;

/** The home card, once this build can reach remote daemons (native shells, or a shipped WASM transport). */
export function registerJoinCard(force = false): void {
  if (cardRegistered || !(force || isTauri() || relayAvailable())) return;
  cardRegistered = true;
  registerPanel({ id: "join", slot: "home", title: "Join or pair", order: 40, component: JoinCard });
}

export function register(): void {
  registerRoute({ path: "/join", component: JoinRoute });
  registerRoute({ path: "/j", component: GuestLanding });
  if (nativePhone()) registerPanel({ id: "opened-links", slot: "sidebar", title: "Opened links", order: 3, component: OpenedLinks });
  // Desktop clients join too (SPEC §10.2); the browser build offers it once a transport exists.
  registerJoinCard();
}
