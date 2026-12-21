import { createSignal, Show } from "solid-js";
import { composerDraft, seedComposer } from "../../shell/composer-chips";
import { type Environment, RpcFailure } from "../../state/environment";
import type { ThreadModel } from "../../state/thread";
import { Button, Dialog, toast } from "../../ui";
import { rewindCanRestoreFiles, rewindSummary } from "./rewind";

function reason(e: unknown): string {
  return e instanceof RpcFailure ? e.error.message : e instanceof Error ? e.message : String(e);
}

/**
 * Confirms "Revert to here" (`thread.rewind`) and runs it. The daemon refuses before changing
 * anything when the harness cannot roll its conversation back or a turn is running; that reason
 * is shown as it said it. On success the message's text goes back into the thread's composer.
 */
export function RewindDialog(props: { env: Environment; thread: ThreadModel; itemId: string | null; onClose: () => void }) {
  const [files, setFiles] = createSignal(false);
  const [busy, setBusy] = createSignal(false);
  const [refusal, setRefusal] = createSignal<string | null>(null);
  const canRestore = () => rewindCanRestoreFiles(props.thread.summary());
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
      const ok = await props.env.call({ type: "thread.rewind", thread_id: props.thread.id, item_id: itemId, files: canRestore() && files() }, { quiet: true });
      if (ok.type === "rewound") {
        // The composer takes a seed only while it is empty: unsent text is not overwritten.
        if (composerDraft(props.env.id, props.thread.id).trim()) {
          const copied = await (navigator.clipboard?.writeText(ok.text) ?? Promise.reject(new Error("no clipboard"))).then(
            () => true,
            () => false,
          );
          toast(
            copied
              ? "Reverted. You have unsent text, so the message was copied to the clipboard instead"
              : "Reverted. You have unsent text, so the message was not put in the composer, and copying it to the clipboard failed",
            copied ? "success" : "warning",
          );
        } else {
          seedComposer(props.env.id, props.thread.id, ok.text);
          toast(ok.files ? "Reverted the conversation and files" : "Reverted the conversation", "success");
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
      title="Revert to this message"
      footer={
        <>
          <Button variant="ghost" onClick={close}>
            Cancel
          </Button>
          <Button variant="danger" disabled={busy()} onClick={() => void rewind()} data-testid="rewind-confirm">
            Revert
          </Button>
        </>
      }
    >
      <div class="stack revert-dialog">
        <p class="small">{rewindSummary(canRestore() && files())}</p>
        <Show when={canRestore()}>
          <label class="checkbox">
            <input type="checkbox" checked={files()} onChange={(e) => setFiles(e.currentTarget.checked)} data-testid="rewind-files" />
            <span>Also restore files to how they were before this message</span>
          </label>
        </Show>
        <Show when={refusal()}>
          {(r) => (
            <p class="revert-refusal" role="alert">
              Not reverted: {r()}
            </p>
          )}
        </Show>
      </div>
    </Dialog>
  );
}
