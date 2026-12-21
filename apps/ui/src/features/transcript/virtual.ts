/**
 * Layout math for the virtualized transcript: per-item heights (measured, else estimated) in a
 * Fenwick tree, so offset-of-index and index-at-offset are O(log n) and a re-measured row is an
 * O(log n) update even in a 10k-item thread. Heights are keyed by item id, not index, so paging
 * older items in at the top keeps every measurement.
 */
export class VirtualLayout {
  #ids: readonly string[] = [];
  #index = new Map<string, number>();
  #sizes = new Float64Array(0);
  #tree = new Float64Array(1);
  readonly #measured = new Map<string, number>();

  constructor(readonly estimate: (id: string) => number) {}

  get count(): number {
    return this.#ids.length;
  }

  get ids(): readonly string[] {
    return this.#ids;
  }

  get total(): number {
    return this.#prefix(this.#ids.length);
  }

  /** O(n); called when the item order changes (appends, history pages), not per token. */
  setIds(ids: readonly string[]): void {
    this.#ids = ids;
    this.#index = new Map(ids.map((id, i) => [id, i]));
    const n = ids.length;
    this.#sizes = new Float64Array(n);
    this.#tree = new Float64Array(n + 1);
    for (let i = 0; i < n; i++) {
      const id = ids[i]!;
      const s = this.#measured.get(id) ?? this.estimate(id);
      this.#sizes[i] = s;
      this.#tree[i + 1] = s;
    }
    // Linear-time Fenwick build.
    for (let i = 1; i <= n; i++) {
      const parent = i + (i & -i);
      if (parent <= n) this.#tree[parent]! += this.#tree[i]!;
    }
    for (const id of this.#measured.keys()) if (!this.#index.has(id)) this.#measured.delete(id);
  }

  indexOf(id: string): number | undefined {
    return this.#index.get(id);
  }

  sizeOf(index: number): number {
    return this.#sizes[index] ?? 0;
  }

  isMeasured(id: string): boolean {
    return this.#measured.has(id);
  }

  /** Records a measured height; returns the change in pixels (0 when unchanged or unknown). */
  measure(id: string, height: number): number {
    const i = this.#index.get(id);
    if (i === undefined) return 0;
    this.#measured.set(id, height);
    const delta = height - this.#sizes[i]!;
    if (delta === 0) return 0;
    this.#sizes[i] = height;
    for (let k = i + 1; k < this.#tree.length; k += k & -k) this.#tree[k]! += delta;
    return delta;
  }

  offsetOf(index: number): number {
    return this.#prefix(Math.max(0, Math.min(index, this.#ids.length)));
  }

  /** The index of the item covering `offset` (clamped to the list). */
  indexAt(offset: number): number {
    const n = this.#ids.length;
    if (n === 0) return 0;
    if (offset <= 0) return 0;
    let pos = 0;
    let rest = offset;
    for (let step = 1 << Math.floor(Math.log2(n)); step > 0; step >>= 1) {
      const next = pos + step;
      if (next <= n && this.#tree[next]! <= rest) {
        pos = next;
        rest -= this.#tree[next]!;
      }
    }
    return Math.min(pos, n - 1);
  }

  /** Half-open index range to render for a viewport, with `overscan` pixels above and below. */
  range(scrollTop: number, viewport: number, overscan: number): [start: number, end: number] {
    if (this.#ids.length === 0) return [0, 0];
    const start = this.indexAt(scrollTop - overscan);
    const end = this.indexAt(scrollTop + viewport + overscan) + 1;
    return [start, Math.min(end, this.#ids.length)];
  }

  #prefix(n: number): number {
    let sum = 0;
    for (let k = n; k > 0; k -= k & -k) sum += this.#tree[k]!;
    return sum;
  }
}

/** Whether a scroll position counts as "at the bottom" for follow-output purposes. */
export function isAtBottom(scrollTop: number, viewport: number, total: number, slack = 4): boolean {
  return total - (scrollTop + viewport) <= slack;
}
