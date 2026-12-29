import { createSignal, For, Show } from "solid-js";
import { writeClipboard } from "../../lib/copy";
import { composerDraft, seedComposer } from "../../shell/composer-chips";
import { type Environment, RpcFailure } from "../../state/environment";
import type { ThreadModel } from "../../state/thread";
import { Button, Dialog, toast } from "../../ui";
import { rewindCanRestoreFiles, rewindOffer, rewindPoints, rewindSummary } from "./rewind";

function reason(e: unknown): string {
  return e instanceof RpcFailure ? e.error.message : e instanceof Error ? e.message : String(e);
}

const STOP_WAIT_MS = 20_000;

/**
 * Stops the running turn and waits until the thread says it has ended. The daemon refuses to stop
 * a turn that is only just starting, so the stop is repeated until it takes.
 */
async function stopTurn(env: Environment, thread: ThreadModel): Promise<void> {
  const run = thread.activeRun();
  const until = Date.now() + STOP_WAIT_MS;
  let stopped = false;
  while (run && thread.activeRun() === run) {
    try {
      if (!stopped) await env.call({ type: "turn.stop", thread_id: thread.id, run_id: run }, { quiet: true });
      stopped = true;
    } catch (e) {
      if (!(e instanceof RpcFailure) || e.error.code !== "conflict" || Date.now() > until) throw e;
    }
    if (Date.now() > until) throw new Error("the running turn has not stopped yet; try again in a moment");
    await new Promise((r) => setTimeout(r, stopped ? 100 : 500));
  }
}

const [picking, setPicking] = createSignal<string | null>(null);

/** Opens the list of a thread's messages to rewind to (the header's button, the phone's menu). */
export function openRewind(envId: string, threadId: string): void {
  setPicking(`${envId}/${threadId}`);
}

/** Your messages in the thread, newest first; picking one goes on to the confirmation. */
export function RewindPicker(props: { env: Environment; thread: ThreadModel; onPick: (itemId: string) => void }) {
  const open = () => picking() === `${props.env.id}/${props.thread.id}`;
  const [loading, setLoading] = createSignal(false);
  /** Why none of the messages can be picked, when that is so. */
  const blocked = () => {
    const offers = rewindPoints(props.thread).map((i) => rewindOffer(props.thread, i));
    const reasons = offers.map((o) => (o.offered ? o.disabled : null));
    return reasons.length > 0 && reasons.every((r) => r !== null) ? reasons[0] : null;
  };
  const more = async () => {
    setLoading(true);
    try {
      await props.env.loadOlder(props.thread.id);
    } finally {
      setLoading(false);
    }
  };
  return (
    <Dialog open={open()} onClose={() => setPicking(null)} title="Rewind the conversation">
      <Show when={open()}>
        <p class="small muted">{blocked() ? `Not possible right now: ${blocked()!.toLowerCase()}.` : "Pick the message to go back to. You confirm in the next step."}</p>
        <ul class="plain-list rewind-list">
          <For each={rewindPoints(props.thread)} fallback={<li class="small muted">No message of yours to go back to yet.</li>}>
            {(item) => {
              const disabled = () => {
                const o = rewindOffer(props.thread, item);
                return o.offered ? o.disabled : null;
              };
              return (
                <li title={disabled() ?? undefined}>
                  <button
                    type="button"
                    class="rewind-point"
                    disabled={!!disabled()}
                    onClick={() => {
                      setPicking(null);
                      props.onPick(item.id);
                    }}
                  >
                    {item.text().trim().slice(0, 300) || "(no text)"}
                  </button>
                </li>
              );
            }}
          </For>
        </ul>
        <Show when={props.thread.hasMoreBefore()}>
          <Button size="sm" variant="ghost" disabled={loading()} onClick={() => void more()}>
            {loading() ? "Loading…" : "Load earlier messages"}
          </Button>
        </Show>
      </Show>
    </Dialog>
  );
}

/**
 * Confirms "Rewind to here" (`thread.rewind`) and runs it. The daemon refuses before changing
 * anything when the harness cannot roll its conversation back or a turn is running; that reason
 * is shown as it said it. On success the message's text goes back into the thread's composer.
 */
export function RewindDialog(props: { env: Environment; thread: ThreadModel; itemId: string | null; onClose: () => void }) {
  const [files, setFiles] = createSignal(false);
  const [busy, setBusy] = createSignal(false);
  const [refusal, setRefusal] = createSignal<string | null>(null);
  const canRestore = () => rewindCanRestoreFiles(props.thread.summary());
  const stops = () => {
    const item = props.itemId ? props.thread.item(props.itemId) : undefined;
    const offer = item ? rewindOffer(props.thread, item) : null;
    return !!offer?.offered && !!offer.stops;
  };
  const close = () => {
    setFiles(false);
    setRefusal(null);
    props.onClose();
  };
  const rewind = async () => {
    const itemId = props.itemId;
    if (!itemId) return;
    setBusy(true);
    setRefusal(null);
    try {
      if (stops()) await stopTurn(props.env, props.thread);
      const ok = await props.env.call({ type: "thread.rewind", thread_id: props.thread.id, item_id: itemId, files: canRestore() && files() }, { quiet: true });
      if (ok.type === "rewound") {
        // The composer takes a seed only while it is empty: unsent text is not overwritten.
        if (composerDraft(props.env.id, props.thread.id).trim()) {
          const copied = await writeClipboard(ok.text);
          toast(
            copied
              ? "Rewound. You have unsent text, so the message was copied to the clipboard instead"
              : "Rewound. You have unsent text, so the message was not put in the composer, and copying it to the clipboard failed",
            copied ? "success" : "warning",
          );
        } else {
          seedComposer(props.env.id, props.thread.id, ok.text);
          toast(ok.files ? "Rewound the conversation and files" : "Rewound the conversation", "success");
        }
      }
      close();
    } catch (e) {
      setRefusal(reason(e));
    } finally {
      setBusy(false);
    }
  };
  return (
    <Dialog
      open={props.itemId !== null}
      onClose={close}
      title="Rewind to this message"
      footer={
        <>
          <Button variant="ghost" onClick={close}>
            Cancel
          </Button>
          <Button variant="danger" disabled={busy()} onClick={() => void rewind()} data-testid="rewind-confirm">
            {busy() && stops() ? "Stopping…" : "Rewind"}
          </Button>
        </>
      }
    >
      <div class="stack revert-dialog">
        <p class="small">{rewindSummary(canRestore() && files(), stops())}</p>
        <Show when={canRestore()}>
          <label class="checkbox">
            <input type="checkbox" checked={files()} onChange={(e) => setFiles(e.currentTarget.checked)} data-testid="rewind-files" />
            <span>Also restore files to how they were before this message</span>
          </label>
        </Show>
        <Show when={refusal()}>
          {(r) => (
            <p class="revert-refusal" role="alert">
              Not rewound: {r()}
            </p>
          )}
        </Show>
      </div>
    </Dialog>
  );
}
