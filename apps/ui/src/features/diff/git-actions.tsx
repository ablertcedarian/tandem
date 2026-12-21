import { createResource, createSignal, For, Show } from "solid-js";
import type { CheckpointInfo, ThreadSummary } from "../../gen/proto";
import type { Environment } from "../../state/environment";
import { RpcFailure } from "../../state/environment";
import { Button, Dialog, Input, toast } from "../../ui";
import { checkpointLabel, turnsDropped } from "./model";

/**
 * Git actions on a thread (SPEC §8): revert to a checkpoint, and give a thread its own worktree
 * before its first turn. The daemon decides; a refusal (a running turn, a harness that cannot
 * roll back its conversation, a checkpoint that was not captured) is shown as the daemon said
 * it, and nothing was changed.
 */

function reason(e: unknown): string {
  return e instanceof RpcFailure ? e.error.message : e instanceof Error ? e.message : String(e);
}

export function RevertDialog(props: { env: Environment; threadId: string; open: boolean; onClose: () => void; onReverted: () => void }) {
  const [picked, setPicked] = createSignal<number | null>(null);
  const [busy, setBusy] = createSignal(false);
  const [refusal, setRefusal] = createSignal<string | null>(null);
  const [checkpoints, { refetch }] = createResource(
    () => (props.open ? { env: props.env, thread: props.threadId } : null),
    async ({ env, thread }) => {
      const ok = await env.call({ type: "git.checkpoints", thread_id: thread }, { quiet: true });
      return ok.type === "checkpoints" ? [...ok.checkpoints].sort((a, b) => b.ordinal - a.ordinal) : [];
    },
  );
  const latest = () => checkpoints()?.[0]?.ordinal ?? 0;
  const close = () => {
    setPicked(null);
    setRefusal(null);
    props.onClose();
  };
  const revert = async () => {
    const to = picked();
    if (to === null) return;
    setBusy(true);
    setRefusal(null);
    try {
      await props.env.call({ type: "git.revert", thread_id: props.threadId, to_ordinal: to }, { quiet: true });
      toast(`Reverted to ${checkpointLabel(to)}`, "success");
      props.onReverted();
      close();
    } catch (e) {
      setRefusal(reason(e));
      void refetch();
    } finally {
      setBusy(false);
    }
  };
  return (
    <Dialog
      open={props.open}
      onClose={close}
      title="Revert to a checkpoint"
      footer={
        <>
          <Button variant="ghost" onClick={close}>
            Cancel
          </Button>
          <Button variant="danger" disabled={picked() === null || busy()} onClick={() => void revert()}>
            {picked() === null ? "Revert" : `Revert to ${checkpointLabel(picked()!)}`}
          </Button>
        </>
      }
    >
      <div class="stack revert-dialog">
        <p class="small">
          Files in the thread's directory go back to how they were at the checkpoint, and later turns are removed from the agent's conversation. Your
          index and HEAD are not touched.
        </p>
        <Show when={checkpoints.loading}>
          <p class="muted small">Loading checkpoints…</p>
        </Show>
        <Show when={checkpoints.error as unknown}>{(e) => <p role="alert">{reason(e())}</p>}</Show>
        <Show when={checkpoints() && checkpoints()!.length === 0}>
          <p class="muted small">This thread has no checkpoints yet.</p>
        </Show>
        <ul class="plain-list checkpoint-list" role="radiogroup" aria-label="Checkpoints">
          <For each={checkpoints() ?? []}>
            {(c: CheckpointInfo) => (
              <li>
                <label class="checkbox" classList={{ muted: c.state !== "captured" }}>
                  <input
                    type="radio"
                    name="checkpoint"
                    value={c.ordinal}
                    disabled={c.state !== "captured"}
                    checked={picked() === c.ordinal}
                    onChange={() => {
                      setPicked(c.ordinal);
                      setRefusal(null);
                    }}
                  />
                  <span>
                    {checkpointLabel(c.ordinal)}
                    <span class="muted small">
                      {" · "}
                      {c.state === "captured" ? `${c.files_changed} ${c.files_changed === 1 ? "file" : "files"} changed` : c.state.replace("_", " ")}
                      {" · "}
                      {new Date(c.captured_ms).toLocaleTimeString()}
                    </span>
                  </span>
                </label>
              </li>
            )}
          </For>
        </ul>
        <Show when={picked() !== null && turnsDropped(latest(), picked()!) > 0}>
          <p class="small" data-testid="revert-drops">
            {turnsDropped(latest(), picked()!)} later {turnsDropped(latest(), picked()!) === 1 ? "turn is" : "turns are"} removed from the conversation.
          </p>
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

export function WorktreeDialog(props: { env: Environment; thread: ThreadSummary; open: boolean; onClose: () => void }) {
  const [branch, setBranch] = createSignal("");
  const [base, setBase] = createSignal("");
  const [busy, setBusy] = createSignal(false);
  const [refusal, setRefusal] = createSignal<string | null>(null);
  const close = () => {
    setRefusal(null);
    props.onClose();
  };
  const create = async () => {
    setBusy(true);
    setRefusal(null);
    try {
      const ok = await props.env.call(
        {
          type: "git.worktree_create",
          thread_id: props.thread.thread_id,
          branch: branch().trim() || null,
          base: base().trim() || null,
        },
        { quiet: true },
      );
      const wt = ok.type === "thread" ? ok.thread.worktree : ok.type === "worktree" ? ok.worktree : null;
      toast(wt ? `Worktree on ${wt.branch}` : "Worktree created", "success");
      close();
    } catch (e) {
      setRefusal(reason(e));
    } finally {
      setBusy(false);
    }
  };
  return (
    <Dialog
      open={props.open}
      onClose={close}
      title="Work in a new worktree"
      footer={
        <>
          <Button variant="ghost" onClick={close}>
            Cancel
          </Button>
          <Button variant="primary" disabled={busy()} onClick={() => void create()}>
            Create worktree
          </Button>
        </>
      }
    >
      <form
        class="stack"
        onSubmit={(e) => {
          e.preventDefault();
          void create();
        }}
      >
        <p class="small">
          The thread gets its own checkout on a new branch, so the agent's changes stay out of the project's working tree. Only possible before the
          thread's first turn.
        </p>
        <Input label="Branch" placeholder="Default: prefix + thread title" value={branch()} onInput={(e) => setBranch(e.currentTarget.value)} />
        <Input label="Base" placeholder="Default: the project's current branch" value={base()} onInput={(e) => setBase(e.currentTarget.value)} />
        <Show when={refusal()}>
          {(r) => (
            <p class="revert-refusal" role="alert">
              Not created: {r()}
            </p>
          )}
        </Show>
      </form>
    </Dialog>
  );
}
