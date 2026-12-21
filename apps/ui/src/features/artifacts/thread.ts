import { type Accessor, createMemo, createRoot } from "solid-js";
import type { ThreadModel } from "../../state/thread";
import { type Artifact, type ArtifactIndex, collectArtifacts, type SourceItem } from "./model";

export interface ThreadArtifacts {
  artifacts: Artifact[];
  byKey: Map<string, Artifact>;
  byItem: ArtifactIndex;
}

const cache = new WeakMap<ThreadModel, Accessor<ThreadArtifacts>>();

/**
 * The thread's artifacts, shared by its transcript cards and its Artifacts panel. Reads only
 * what detection needs: the metadata of file edits and the text of finished replies, so a
 * streaming reply or a command's output does not recompute it on every delta.
 */
export function threadArtifacts(thread: ThreadModel): Accessor<ThreadArtifacts> {
  let memo = cache.get(thread);
  if (!memo) {
    // Lives as long as the thread model (the cache is weak); nothing to dispose before that.
    memo = createRoot(() =>
      createMemo<ThreadArtifacts>(() => {
        const items: SourceItem[] = [];
        for (const id of thread.order()) {
          const item = thread.item(id);
          if (!item) continue;
          if (item.kind === "file_change") {
            items.push({ id, ordinal: item.ordinal, kind: item.kind, status: item.status(), meta: item.meta(), text: "" });
          } else if (item.kind === "assistant_message") {
            const status = item.status();
            items.push({ id, ordinal: item.ordinal, kind: item.kind, status, meta: {}, text: status === "completed" ? item.text() : "" });
          }
        }
        const { artifacts, byItem } = collectArtifacts(items);
        return { artifacts, byItem, byKey: new Map(artifacts.map((a) => [a.key, a])) };
      }),
    );
    cache.set(thread, memo);
  }
  return memo;
}
