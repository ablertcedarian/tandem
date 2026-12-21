import { createMemo, createSignal, onCleanup, Show } from "solid-js";
import type { ThreadModel } from "../../state/thread";
import { type ActivityItem, activityVerb, formatElapsed, formatTokens } from "./model";

function* newestFirst(thread: ThreadModel): Generator<ActivityItem> {
  const order = thread.order();
  for (let i = order.length - 1; i >= 0; i--) {
    const item = thread.item(order[i]!);
    if (item) yield { kind: item.kind, status: item.status(), parent: item.meta().parent_item_id ?? null };
  }
}

/** "✻ Thinking… 12s · ↓ 1.2k tokens · esc to stop" while a turn runs. */
export function ActivityLine(props: { thread: ThreadModel }) {
  const t = props.thread;
  const [now, setNow] = createSignal(Date.now());
  const timer = setInterval(() => setNow(Date.now()), 1000);
  onCleanup(() => clearInterval(timer));
  const verb = createMemo(() => activityVerb(t.summary()?.status, newestFirst(t)));
  const waiting = () => verb().startsWith("Waiting for your");
  const elapsed = () => {
    const start = t.runStartedMs();
    return start == null ? null : formatElapsed(now() - start);
  };
  const tokens = () => t.usage()?.output ?? 0;
  return (
    <Show when={t.activeRun()}>
      <div class="activity-line" classList={{ "is-waiting": waiting() }} role="status" aria-live="off" data-testid="activity-line">
        <span class="activity-glyph" aria-hidden="true">
          ✻
        </span>
        <span class="activity-verb">{verb()}…</span>
        <span class="activity-meta">
          <Show when={elapsed()}>{(e) => <span data-testid="activity-elapsed">{e()}</span>}</Show>
          <Show when={tokens() > 0}>
            <span>· ↓ {formatTokens(tokens())} tokens</span>
          </Show>
          <span>· esc to stop</span>
        </span>
      </div>
    </Show>
  );
}
