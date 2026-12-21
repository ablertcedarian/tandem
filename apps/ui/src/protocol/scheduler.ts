/**
 * Queues work as it arrives and runs it once per animation frame, so however many batches the
 * worker posts between two frames, the stores see one reactive flush (R4 §8.6).
 */
export class FrameScheduler<T> {
  #queue: T[] = [];
  #scheduled = false;

  constructor(
    readonly run: (items: T[]) => void,
    readonly requestFrame: (cb: () => void) => void = (cb) => requestAnimationFrame(() => cb()),
  ) {}

  push(item: T): void {
    this.#queue.push(item);
    if (this.#scheduled) return;
    this.#scheduled = true;
    this.requestFrame(() => this.flush());
  }

  /** Runs everything queued now (tests, and before tearing a connection down). */
  flush(): void {
    this.#scheduled = false;
    if (this.#queue.length === 0) return;
    const items = this.#queue;
    this.#queue = [];
    this.run(items);
  }

  get pending(): number {
    return this.#queue.length;
  }
}
