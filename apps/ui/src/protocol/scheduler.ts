/** How long queued work waits for a frame before it runs without one. */
const NO_FRAME_MS = 50;

/**
 * The next animation frame, or a timer when none comes. A covered window or a page in the
 * background gets no frames at all; waiting for one left the daemon's Welcome unread until the
 * user came back, and only then did the thread start to load.
 */
export function nextFrame(cb: () => void): void {
  let ran = false;
  const once = () => {
    if (ran) return;
    ran = true;
    cancelAnimationFrame(frame);
    clearTimeout(timer);
    cb();
  };
  const timer = setTimeout(once, NO_FRAME_MS);
  const frame = requestAnimationFrame(once);
}

/**
 * Queues work as it arrives and runs it once per animation frame, so however many batches the
 * worker posts between two frames, the stores see one reactive flush (R4 §8.6).
 */
export class FrameScheduler<T> {
  #queue: T[] = [];
  #scheduled = false;

  constructor(
    readonly run: (items: T[]) => void,
    readonly requestFrame: (cb: () => void) => void = nextFrame,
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
