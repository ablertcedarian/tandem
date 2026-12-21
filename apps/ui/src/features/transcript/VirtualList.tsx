import { type Accessor, createEffect, createMemo, createSignal, For, type JSX, on, onCleanup, onMount, untrack } from "solid-js";
import { isAtBottom, VirtualLayout } from "./virtual";

export interface VirtualListProps {
  ids: Accessor<readonly string[]>;
  /** Height guess before a row is measured; per item kind and length bucket (R4 §8.6). */
  estimate: (id: string) => number;
  children: (id: string) => JSX.Element;
  /** Keep the newest row in view while the user is at the bottom. */
  follow?: boolean;
  overscan?: number;
  class?: string;
  /** Called when the user scrolls near the top (page in older items). */
  onReachTop?: () => void;
  /** Reports whether the view is pinned to the newest row (drives "Jump to latest"). */
  onAtBottom?: (atBottom: boolean) => void;
  /** Receives imperative controls once mounted. */
  ref?: (api: VirtualListApi) => void;
}

export interface VirtualListApi {
  scrollToBottom(): void;
  scrollToId(id: string): void;
}

/**
 * Chat-style virtual list. Rows are absolutely positioned at offsets from `VirtualLayout`; a
 * shared ResizeObserver feeds real heights back. Rules from T3's LegendList experience (R4 §8.6):
 * stick to the bottom only while the user is there, keep the content under the viewport still
 * when rows above it change size or older rows are paged in, keep rows holding the text
 * selection mounted, and turn off native `overflow-anchor`.
 */
export function VirtualList(props: VirtualListProps) {
  const layout = new VirtualLayout(props.estimate);
  const overscan = () => props.overscan ?? 600;
  const [scrollTop, setScrollTop] = createSignal(0);
  const [viewport, setViewport] = createSignal(0);
  // Bumped whenever the layout changes; offsets and the range read it.
  const [version, setVersion] = createSignal(0);
  const [pinned, setPinned] = createSignal<ReadonlySet<string>>(new Set());
  let el!: HTMLDivElement;
  let atBottom = true;
  let programmatic = false;
  const setAtBottom = (v: boolean) => {
    if (v === atBottom) return;
    atBottom = v;
    props.onAtBottom?.(v);
  };

  const bump = () => setVersion((v) => v + 1);

  const scrollTo = (top: number) => {
    const max = Math.max(0, layout.total - el.clientHeight);
    const next = Math.max(0, Math.min(top, max));
    if (Math.abs(el.scrollTop - next) < 0.5) return;
    programmatic = true;
    el.scrollTop = next;
    setScrollTop(next);
  };

  const stickIfFollowing = () => {
    if (props.follow !== false && atBottom) scrollTo(layout.total);
  };

  // Order changes: re-layout, keeping the first visible row where it was unless following.
  createEffect(
    on(props.ids, (ids) => {
      const prevTop = el ? el.scrollTop : 0;
      const anchorIndex = layout.count > 0 ? layout.indexAt(prevTop) : -1;
      const anchorId = anchorIndex >= 0 ? layout.ids[anchorIndex] : undefined;
      const anchorDelta = anchorId !== undefined ? prevTop - layout.offsetOf(anchorIndex) : 0;
      layout.setIds(ids);
      bump();
      if (!el) return;
      if (props.follow !== false && atBottom) return queueMicrotask(stickIfFollowing);
      const moved = anchorId !== undefined ? layout.indexOf(anchorId) : undefined;
      if (moved !== undefined) scrollTo(layout.offsetOf(moved) + anchorDelta);
    }),
  );

  const range = createMemo(() => {
    version();
    return layout.range(scrollTop(), viewport(), overscan());
  });

  const visible = createMemo<string[]>((prev) => {
    const [start, end] = range();
    const ids = layout.ids;
    const out = ids.slice(start, end);
    for (const id of pinned()) {
      const i = layout.indexOf(id);
      if (i !== undefined && (i < start || i >= end)) out.push(id);
    }
    // Same rows in the same order: keep the old array so <For> does no work.
    if (prev && prev.length === out.length && prev.every((id, i) => id === out[i])) return prev;
    return out;
  });

  const observed = new Map<Element, string>();
  const resize = new ResizeObserver((entries) => {
    let changed = false;
    let above = 0;
    const firstVisible = layout.indexAt(el.scrollTop);
    for (const e of entries) {
      const id = observed.get(e.target);
      if (id === undefined) continue;
      const h = e.borderBoxSize?.[0]?.blockSize ?? (e.target as HTMLElement).offsetHeight;
      const delta = layout.measure(id, h);
      if (delta === 0) continue;
      changed = true;
      const i = layout.indexOf(id);
      if (i !== undefined && i < firstVisible) above += delta;
    }
    if (!changed) return;
    bump();
    if (props.follow !== false && atBottom) stickIfFollowing();
    else if (above !== 0) scrollTo(el.scrollTop + above);
  });

  const onScroll = () => {
    const top = el.scrollTop;
    setScrollTop(top);
    // Near the top pages older rows in whoever scrolled (the caller dedups): a programmatic
    // scroll that the browser clamped may never send its own event, and the flag would then
    // swallow the user's scroll to the top.
    if (top < overscan() && props.onReachTop) props.onReachTop();
    if (programmatic) {
      programmatic = false;
      return;
    }
    setAtBottom(isAtBottom(top, el.clientHeight, layout.total));
  };

  // Rows that hold part of the selection stay mounted, or scrolling would drop the selection.
  const onSelection = () => {
    const sel = document.getSelection();
    const next = new Set<string>();
    if (sel && !sel.isCollapsed) {
      for (const node of [sel.anchorNode, sel.focusNode]) {
        const row = (node instanceof Element ? node : node?.parentElement)?.closest<HTMLElement>("[data-vrow]");
        if (row && el.contains(row)) next.add(row.dataset.vrow!);
      }
    }
    const prev = untrack(pinned);
    if (next.size !== prev.size || [...next].some((id) => !prev.has(id))) setPinned(next);
  };

  onMount(() => {
    const vp = new ResizeObserver(() => {
      setViewport(el.clientHeight);
      stickIfFollowing();
    });
    vp.observe(el);
    setViewport(el.clientHeight);
    document.addEventListener("selectionchange", onSelection);
    queueMicrotask(stickIfFollowing);
    props.ref?.({
      scrollToBottom: () => {
        setAtBottom(true);
        scrollTo(layout.total);
      },
      scrollToId: (id) => {
        const i = layout.indexOf(id);
        if (i === undefined) return;
        setAtBottom(false);
        scrollTo(layout.offsetOf(i));
      },
    });
    onCleanup(() => {
      vp.disconnect();
      resize.disconnect();
      document.removeEventListener("selectionchange", onSelection);
    });
  });

  return (
    <div ref={el} class={`vlist ${props.class ?? ""}`} onScroll={onScroll} data-testid="vlist">
      <div class="vlist-spacer" style={{ height: `${(version(), layout.total)}px` }}>
        <For each={visible()}>
          {(id) => {
            const top = createMemo(() => {
              version();
              const i = layout.indexOf(id);
              return i === undefined ? 0 : layout.offsetOf(i);
            });
            return (
              <div
                class="vlist-row"
                data-vrow={id}
                style={{ transform: `translateY(${top()}px)` }}
                ref={(row) => {
                  observed.set(row, id);
                  resize.observe(row);
                  onCleanup(() => {
                    resize.unobserve(row);
                    observed.delete(row);
                  });
                }}
              >
                {props.children(id)}
              </div>
            );
          }}
        </For>
      </div>
    </div>
  );
}
