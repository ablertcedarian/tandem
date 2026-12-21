import { type Accessor, createSignal } from "solid-js";
import type { DeviceInfo, Enrollment, EnrollState, Role } from "../../gen/proto";
import { type Connector, Environment, type EnvironmentInit, RpcFailure } from "../../state/environment";
import type { EnrollmentStore, RelayEnvConfig } from "./keystore";
import type { JoinLink } from "./links";

/**
 * The joining side of pairing and invites (SPEC §10.2, `docs/M5-INTERFACES.md` §4 "Flows",
 * §10, §15). The device connects over the link's best route with its psk and is a `Pending` principal
 * until the daemon enrolls it:
 *
 * - pairing: `pairing.claim` → `awaiting_confirmation`; this screen shows the SAS of its own
 *   handshake and the owner types it on an already-trusted client (`pairing.confirm`);
 * - invite: `invite.knock` → `admitted` at once (knock off) or `awaiting_owner` until the owner
 *   answers the knock (`invite.admit`).
 *
 * On admission the daemon sends `Enrolled` (secret, channel 0) and `Goaway{reconnect}`. The flow
 * stores the enrollment (keychain / IndexedDB), drops the pending connection (its link secret is
 * single use) and adds the enrolled environment, which reconnects with the device psk.
 */

export type JoinPhase =
  | { kind: "connecting" }
  | { kind: "awaiting_confirmation"; sas: string | null }
  | { kind: "awaiting_owner" }
  | { kind: "saving" }
  | { kind: "joined"; envId: string }
  | { kind: "refused"; message: string }
  | { kind: "expired"; message: string }
  | { kind: "failed"; message: string };

export interface JoinDeps {
  /** Makes the pending environment (not registered in the sidebar). */
  makeEnvironment?: (init: EnvironmentInit) => Environment;
  /** The relay connector for the link, and the SAS of its handshake. */
  connection(envId: string, link: JoinLink): { connector: Connector; sas(): Promise<string | null> };
  enrollments: EnrollmentStore;
  saveConfig(cfg: RelayEnvConfig): void;
  /** Adds and connects the enrolled environment (the sidebar's). */
  addEnrolled(cfg: RelayEnvConfig): void;
  device: DeviceInfo;
  newId(): string;
}

export interface JoinOptions {
  /** Name shown to the owner on a knock (guests); defaults to the device name. */
  name?: string;
  requestedRole?: Role | null;
}

const ENROLL_TIMEOUT_MS = 10 * 60 * 1000;

export class JoinFlow {
  readonly phase: Accessor<JoinPhase>;
  readonly #setPhase: (p: JoinPhase) => void;
  readonly envId: string;
  #env: Environment | null = null;
  #conn: { connector: Connector; sas(): Promise<string | null> } | null = null;
  #done = false;
  #offEnrolled: (() => void) | null = null;
  #timer: ReturnType<typeof setTimeout> | null = null;

  constructor(
    readonly link: JoinLink,
    readonly deps: JoinDeps,
    readonly opts: JoinOptions = {},
  ) {
    const [phase, setPhase] = createSignal<JoinPhase>({ kind: "connecting" });
    this.phase = phase;
    this.#setPhase = setPhase;
    this.envId = deps.newId();
  }

  /** Connects with the link psk and claims (pairing) or knocks (invite). */
  start(): void {
    const conn = this.deps.connection(this.envId, this.link);
    this.#conn = conn;
    const init: EnvironmentInit = {
      id: this.envId,
      label: this.link.n,
      connector: conn.connector,
      device: this.deps.device,
      onError: () => {},
    };
    const env = this.deps.makeEnvironment ? this.deps.makeEnvironment(init) : new Environment(init);
    this.#env = env;
    this.#offEnrolled = env.onEnrolled((e) => void this.#enrolled(e));
    this.#timer = setTimeout(() => this.#finish({ kind: "expired", message: "Nobody admitted this device within 10 minutes." }), ENROLL_TIMEOUT_MS);
    env.connect();
    void this.#ask(env);
  }

  async #ask(env: Environment): Promise<void> {
    const l = this.link;
    try {
      const ok =
        l.kind === "pairing"
          ? await env.call({ type: "pairing.claim", pairing_id: l.p, device: this.deps.device }, { quiet: true })
          : await env.call(
              {
                type: "invite.knock",
                invite_id: l.i,
                name: this.opts.name ?? this.deps.device.name,
                device: this.deps.device,
                requested_role: this.opts.requestedRole ?? null,
              },
              { quiet: true },
            );
      if (ok.type !== "enroll") throw new Error(`The machine sent an unexpected reply (${ok.type}); it may run a different tandem version`);
      await this.#onState(ok.state);
    } catch (e) {
      if (this.#done) return;
      const err = e as Error;
      if (err instanceof RpcFailure && err.error.code === "forbidden") return this.#finish({ kind: "refused", message: "The daemon refused this link." });
      if (err instanceof RpcFailure && err.error.code === "not_found") return this.#finish({ kind: "expired", message: "This link was already used, revoked or has expired." });
      this.#finish({ kind: "failed", message: err.message });
    }
  }

  async #onState(state: EnrollState): Promise<void> {
    if (this.#done) return;
    switch (state) {
      case "awaiting_confirmation":
        this.#setPhase({ kind: "awaiting_confirmation", sas: null });
        this.#setPhase({ kind: "awaiting_confirmation", sas: (await this.#conn?.sas().catch(() => null)) ?? null });
        return;
      case "awaiting_owner":
        this.#setPhase({ kind: "awaiting_owner" });
        return;
      case "admitted":
        // `Enrolled` follows on channel 0 (it may already have arrived).
        if (this.phase().kind !== "saving" && this.phase().kind !== "joined") this.#setPhase({ kind: "saving" });
        return;
      case "refused":
        return this.#finish({ kind: "refused", message: "The owner refused this device." });
      case "expired":
        return this.#finish({ kind: "expired", message: "This link has expired; ask for a new one." });
    }
  }

  async #enrolled(e: Enrollment): Promise<void> {
    if (this.#done) return;
    this.#setPhase({ kind: "saving" });
    const cfg: RelayEnvConfig = {
      id: this.envId,
      label: this.link.n,
      relay: this.link.relay,
      daemon_id: this.link.d,
      dk: this.link.dk,
      via: this.link.kind,
      expires_ms: e.expires_ms ?? null,
    };
    try {
      await this.deps.enrollments.store(this.envId, e, this.link);
    } catch (err) {
      return this.#finish({ kind: "failed", message: `could not save the enrollment: ${(err as Error).message}` });
    }
    // The pending connection's secret is spent; the enrolled environment uses the device psk.
    this.#teardown();
    this.deps.saveConfig(cfg);
    this.deps.addEnrolled(cfg);
    this.#done = true;
    this.#setPhase({ kind: "joined", envId: this.envId });
  }

  /** Why the pending connection is down, while it retries (relay offline, link refused, ...). */
  connectionError(): string | null {
    return this.#env && this.#env.state() !== "connected" ? this.#env.lastError() : null;
  }

  /** The user gave up (or left the screen). */
  cancel(): void {
    if (this.#done) return;
    this.#finish({ kind: "failed", message: "Cancelled." });
  }

  #finish(p: JoinPhase): void {
    if (this.#done) return;
    this.#done = true;
    this.#teardown();
    this.#setPhase(p);
  }

  #teardown(): void {
    if (this.#timer) clearTimeout(this.#timer);
    this.#timer = null;
    this.#offEnrolled?.();
    this.#offEnrolled = null;
    this.#env?.disconnect();
    this.#env = null;
  }
}
