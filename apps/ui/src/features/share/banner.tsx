import { createEffect, createResource, createSignal, For, on, onCleanup, Show } from "solid-js";
import type { ThreadContext } from "../../shell/extensions";
import type { Environment } from "../../state/environment";
import { displayName, may, ROLE_HINT, ROLE_LABEL, roleIn } from "../../state/roles";
import { Button, Icon, toast } from "../../ui";
import { capSummary, initials, otherPeers, shareMembers, sharedLine } from "./model";
import { loadMembers } from "./store";

/** Clients refresh presence at least this often; the daemon expires entries after 30 s. */
export const PRESENCE_HEARTBEAT_MS = 10_000;
/** Typing ends this long after the last keystroke in the composer. */
const TYPING_IDLE_MS = 4_000;

/**
 * Sends this client's presence for the open thread (SPEC §10.4): on open, every 10 s, and when
 * typing in the composer starts or stops. Typing is noticed from input events inside
 * `.composer`, so the composer needs no hook.
 */
function usePresence(env: Environment, threadId: string) {
  const [typing, setTyping] = createSignal(false);
  let idle: ReturnType<typeof setTimeout> | undefined;
  const send = () => {
    if (env.state() !== "connected" || !may(roleIn(env.welcome(), threadId), "presence")) return;
    void env.call({ type: "presence.update", thread_id: threadId, typing: typing() }, { quiet: true }).catch(() => {});
  };
  createEffect(on([() => env.state(), typing], send));
  const beat = setInterval(send, PRESENCE_HEARTBEAT_MS);
  const onInput = (e: Event) => {
    const el = e.target as Element | null;
    if (!el?.closest?.(".composer")) return;
    if (!typing()) setTyping(true);
    clearTimeout(idle);
    idle = setTimeout(() => setTyping(false), TYPING_IDLE_MS);
  };
  document.addEventListener("input", onInput, true);
  onCleanup(() => {
    clearInterval(beat);
    clearTimeout(idle);
    document.removeEventListener("input", onInput, true);
  });
}

/**
 * Top of a thread: "Shared · N watching" with who is here (and who is typing), the role this
 * client joined with, and the taint indicator with the owner's Clear (SPEC §10.3, §10.4).
 */
export function ShareBanner(props: Partial<ThreadContext>) {
  const env = props.env!;
  const threadId = props.threadId!;
  const thread = env.thread(threadId);
  usePresence(env, threadId);
  const role = () => roleIn(env.welcome(), threadId);
  const owner = () => role() === "owner";
  const me = () => env.welcome()?.principal.id;
  const [members] = createResource(
    () => (owner() && env.state() === "connected" ? thread.shareEpoch() + 1 : false),
    (epoch) => loadMembers(env, threadId, epoch as number).then((l) => shareMembers(l.members).length).catch(() => 0),
  );
  const peers = () => otherPeers(thread.presence(), me());
  const line = () =>
    sharedLine({
      watchers: thread.summary()?.watchers ?? 0,
      members: owner() ? (members() ?? 0) : 1,
      peers: thread.presence().length,
    });
  const tainted = () => !!thread.summary()?.tainted;
  const [clearing, setClearing] = createSignal(false);
  const clear = async () => {
    setClearing(true);
    try {
      await env.call({ type: "thread.clear_taint", thread_id: threadId });
      toast("Taint cleared: your turns run uncapped again.", "success");
    } catch (e) {
      toast((e as Error).message, "error");
    } finally {
      setClearing(false);
    }
  };
  return (
    <Show when={line() || tainted() || (role() && !owner())}>
      <div class="share-banner" data-testid="share-banner">
        <Show when={line()}>
          <span class="share-state" data-testid="share-state">
            <span class="share-dot" aria-hidden="true" />
            {line()}
          </span>
        </Show>
        <Show when={peers().length > 0}>
          <ul class="presence-list" aria-label="Here now">
            <For each={peers()}>
              {(p) => (
                <li class="presence-peer" classList={{ typing: !!p.typing }} title={`${p.label} (${p.client})${p.typing ? " is typing" : ""}`} data-peer={p.label}>
                  <span class="avatar" aria-hidden="true">
                    {initials(p.label)}
                  </span>
                  <bdi class="presence-name">{p.label}</bdi>
                  <Show when={p.typing}>
                    <span class="presence-typing">typing…</span>
                  </Show>
                </li>
              )}
            </For>
          </ul>
        </Show>
        <Show when={role() && !owner() ? role() : null}>
          {(r) => (
            <span class="role-chip" data-testid="my-role" title={`You can ${ROLE_HINT[r()]}`}>
              {ROLE_LABEL[r()]} · {ROLE_HINT[r()]}
            </span>
          )}
        </Show>
        <Show when={tainted()}>
          <div class="taint" role="status" data-testid="taint">
            <span class="taint-icon" aria-hidden="true">
              <Icon name="warning" size={14} />
            </span>
            <span>
              Input from others reached this thread, so every turn stays capped ({capSummary(thread.summary()?.taint_cap)})
              {owner() ? " until you clear it." : " until the owner clears it."}
            </span>
            <Show when={owner()}>
              <Button size="sm" variant="secondary" disabled={clearing()} onClick={() => void clear()}>
                Clear taint
              </Button>
            </Show>
          </div>
        </Show>
      </div>
    </Show>
  );
}

/** One person, one line, never interpreted as markup or bidi controls. */
export function PersonName(props: { name: string | null | undefined }) {
  return <bdi class="person-name">{displayName(props.name)}</bdi>;
}
