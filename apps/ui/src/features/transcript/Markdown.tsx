import { createEffect, createSignal, For, on, onCleanup, Show } from "solid-js";
import { enhanceHtmlPreviews } from "../../lib/isolation/frame";
import { renderMath } from "./markdown/render-math";
import { markdownScheduler } from "./markdown/client";
import type { RenderedBlock } from "./markdown/render";
import { placeTail, streamedSuffix } from "./markdown/tail";
import { enhanceTables } from "./markdown/tables";

/** What the worker last rendered for this item: the source text and its blocks. */
interface Rendered {
  text: string;
  blocks: RenderedBlock[];
}

/**
 * Renders markdown parsed in the worker. Until the first result arrives the raw text shows as
 * plain pre-wrapped text, so a row is never blank. Each block's sanitized HTML is inserted once
 * as a static island; while an answer streams only the tail block's node is replaced.
 *
 * Text that arrived after the worker's last render is shown as a raw text node at the end of the
 * tail block (or as a plain block after it, when it starts a new one; see `placeTail`) in the
 * same frame as the store write, so a streamed token reaches the screen on the next paint instead of after a worker round trip (SPEC §0 frame -> paint); the next worker
 * result replaces it with formatted HTML.
 */
export function Markdown(props: { id: string; text: string; final: boolean }) {
  const scheduler = markdownScheduler();
  const [rendered, setRendered] = createSignal<Rendered | null>(null);
  createEffect(
    on(
      () => [props.text, props.final] as const,
      ([text, final]) => scheduler.request(props.id, text, (blocks, src) => setRendered({ text: src, blocks }), final),
    ),
  );
  onCleanup(() => scheduler.release(props.id));

  let root: HTMLDivElement | undefined;
  let tail: Text | null = null;
  createEffect(() => {
    const r = rendered();
    const text = props.text;
    if (!r || !root) return;
    tail = placeTail(root, tail, streamedSuffix(r.text, text), r.text);
  });

  return (
    <Show when={rendered()} fallback={<div class="md md-plain">{props.text}</div>}>
      {(r) => (
        <div class="md" ref={root}>
          <For each={r().blocks}>{(block) => <MdBlock html={block.html} final={props.final} />}</For>
        </div>
      )}
    </Show>
  );
}

/** One rendered block. M5 content isolation: once final, ```html blocks get an isolated preview (lib/isolation). */
function MdBlock(props: { html: string; final: boolean }) {
  let el!: HTMLDivElement;
  createEffect(() => {
    props.html; // re-run after the block's HTML is replaced
    renderMath(el);
    enhanceTables(el);
    if (props.final) enhanceHtmlPreviews(el);
  });
  return <div class="md-block" ref={el} innerHTML={props.html} />;
}
