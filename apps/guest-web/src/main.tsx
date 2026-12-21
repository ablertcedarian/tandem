import { render } from "solid-js/web";
import * as approvals from "../../ui/src/features/approvals";
import * as composer from "../../ui/src/features/composer";
import * as diff from "../../ui/src/features/diff";
import * as join from "../../ui/src/features/join";
import { setRelaySessionFactory } from "../../ui/src/features/join";
import { addRelayEnvironment, connectSavedRelayEnvironments, type RelaySessionFactory } from "../../ui/src/features/join/relay";
import { enrollmentKey, saveRelayConfig } from "../../ui/src/features/join/keystore";
import * as notifications from "../../ui/src/features/notifications";
import * as palette from "../../ui/src/features/palette";
import * as threads from "../../ui/src/features/threads";
import * as transcript from "../../ui/src/features/transcript";
import { DevRelaySession, type RelaySessionLike } from "../../ui/src/protocol/client";
import { App } from "../../ui/src/shell/App";
import { environments } from "../../ui/src/shell/context";
import { registerPanel } from "../../ui/src/shell/extensions";
import { applyTheme } from "../../ui/src/shell/theme";
import "../../ui/src/styles/theme.css";
import "../../ui/src/styles/app.css";
import { GuestAbout } from "./about";

/**
 * Guest web entry (SPEC §10.7): the browser client for people joining someone's session by
 * invite. It carries only what a guest can use: join, the threads they were let into, the
 * transcript, the composer (drivers), approvals (approvers), the diff and notifications. Owner
 * features (accounts, MCP, settings, terminals, sharing, model/mode) are not in this bundle at
 * all. Transport: the WASM relay session (`crates/tandem-client-wasm`, relay track) loaded from
 * this same origin; development builds can point at a dev WebSocket instead.
 */

/** The WASM transport, served next to this bundle (`wasm/`), if this build ships it. */
async function wasmFactory(): Promise<RelaySessionFactory | null> {
  try {
    const url = new URL(`${import.meta.env.BASE_URL}wasm/tandem_client_wasm.js`, location.origin).href;
    const mod = (await import(/* @vite-ignore */ url)) as {
      default?: () => Promise<unknown>;
      RelaySession: {
        fromLink(fragment: string, keys: unknown): Promise<RelaySessionLike>;
        /** Enrolled reconnect: reads `enrollment:<daemon_id>` (M5-INTERFACES §10, guest key store). */
        fromEnrollment?(daemonId: string, keys: unknown): Promise<RelaySessionLike>;
      };
    };
    await mod.default?.();
    return async ({ daemonId, link, keyStore }) => {
      // Joining: the link's pairing/invite psk. Enrolled: the device psk from the stored record;
      // the spent link secret is never kept or reused.
      if (link) return mod.RelaySession.fromLink(link.fragment, keyStore);
      if (!mod.RelaySession.fromEnrollment) throw new Error("this build cannot reconnect an enrolled device yet");
      if ((await keyStore.get(enrollmentKey(daemonId))) == null) throw new Error("no enrollment stored for this daemon; join again");
      return mod.RelaySession.fromEnrollment(daemonId, keyStore);
    };
  } catch {
    return null;
  }
}

/**
 * Development builds only (`VITE_GUEST_DEV=1`): `?devrelay=ws://127.0.0.1:port&token=…` adds an
 * environment over the dev WebSocket through the same relay-session adapter. The published
 * build drops this branch at compile time, and its CSP would refuse the socket anyway.
 */
function devRelay(): boolean {
  if (import.meta.env.VITE_GUEST_DEV !== "1") return false;
  const q = new URL(location.href).searchParams;
  const url = q.get("devrelay");
  if (!url) return false;
  const token = q.get("token") ?? "";
  setRelaySessionFactory(() => new DevRelaySession(url, token));
  const cfg = { id: "devrelay", label: "dev relay", relay: url, daemon_id: "DEV", dk: "", via: "invite" as const };
  saveRelayConfig(cfg);
  history.replaceState(null, "", location.pathname);
  addRelayEnvironment(environments, cfg);
  return true;
}

async function main(): Promise<void> {
  applyTheme();
  const dev = devRelay();
  if (!dev) {
    const f = await wasmFactory();
    if (f) setRelaySessionFactory(f);
  }
  for (const f of [threads, transcript, composer, approvals, diff, notifications, palette, join]) f.register();
  registerPanel({ id: "guest-about", slot: "home", title: "About this page", order: 90, component: GuestAbout });
  if (!dev) connectSavedRelayEnvironments(environments);
  render(() => <App />, document.getElementById("root")!);
}

void main();
