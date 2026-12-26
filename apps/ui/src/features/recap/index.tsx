import { createMemo, createSignal, Show } from "solid-js";
import { registerPanel, type ThreadContext } from "../../shell/extensions";
import { Icon } from "../../ui";
import { ago } from "../pr/model";
import { lastRunId, recapHidden, recapStale } from "./model";

/**
 * The recap at the bottom of a thread: goal, where it stands, what is next. The daemon writes it
 * after a turn (`threads.recap`) and sends it on the thread's summary. Model text, shown as
 * plain text. Folding it applies to every thread and is remembered.
 */

const KEY = "tandem.recap.folded";

function stored(): boolean {
  try {
    return globalThis.localStorage?.getItem(KEY) === "1";
  } catch {
    return false;
  }
}

const [folded, setFolded] = createSignal(stored());

function toggle(): void {
  const next = !folded();
  setFolded(next);
  try {
    globalThis.localStorage?.setItem(KEY, next ? "1" : "0");
  } catch {
    // Private mode: the choice lasts for this page.
  }
}

function Recap(props: Partial<ThreadContext>) {
  const thread = createMemo(() => props.env!.thread(props.threadId!));
  const recap = createMemo(() => {
    const s = thread().summary();
    return s?.recap && !recapHidden(s.status, thread().activeRun()) ? s.recap : null;
  });
  const stale = createMemo(() => {
    const r = recap();
    const t = thread();
    return !!r && recapStale(r, lastRunId(t.order().map((id) => t.item(id))));
  });
  return (
    <Show when={recap()}>
      {(r) => (
        <section class="recap" aria-label="Summary" data-testid="recap">
          <button type="button" class="recap-head" aria-expanded={!folded()} onClick={toggle} title={folded() ? "Show the summary" : "Fold the summary"}>
            <Icon name={folded() ? "chevron-right" : "chevron-down"} size={12} />
            <span class="recap-title">Summary</span>
            <Show when={folded()}>
              <span class="recap-line">{r().next ?? r().state}</span>
            </Show>
            <span class="recap-when">{stale() ? "from before the latest turn" : ago(r().made_ms)}</span>
          </button>
          <Show when={!folded()}>
            <dl class="recap-body">
              <dt>Goal</dt>
              <dd>{r().goal}</dd>
              <dt>Now</dt>
              <dd>{r().state}</dd>
              <Show when={r().next}>
                <dt>Next</dt>
                <dd class="recap-next">{r().next}</dd>
              </Show>
            </dl>
          </Show>
        </section>
      )}
    </Show>
  );
}

export function register(): void {
  registerPanel({ id: "recap", slot: "thread-footer", title: "Summary", order: 2, component: Recap });
}
