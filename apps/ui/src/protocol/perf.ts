/**
 * bench/ui hooks (SPEC §13). The bench harness (`tandemd serve --bench-harness`) stamps every
 * streamed token with its emit time, `~T<epoch µs>~`. When a page defines
 * `globalThis.__tandemPerf` before the app starts (a Playwright init script does), the decode
 * worker reports when each stamp's payload arrived, and the bench pairs that with when the
 * stamp reached the DOM. Without the global nothing is scanned.
 */

export interface PerfSink {
  /** `[stamp µs, arrival epoch ms]`, appended as payloads arrive in the decode worker. */
  arrivals: [number, number][];
  /** `[stamp µs, epoch ms]` when the decoded batch holding the stamp reached the main thread. */
  main?: [number, number][];
}

const STAMP = /~T(\d{13,17})~/g;

/** Appends `[stamp, at]` for every stamp in a decoded delta's text. */
export function scanTextStamps(text: string, at: number, out: [number, number][]): void {
  if (!text.includes("~T")) return;
  for (const m of text.matchAll(STAMP)) out.push([Number(m[1]), at]);
}

export function perfSink(): PerfSink | undefined {
  return (globalThis as { __tandemPerf?: PerfSink }).__tandemPerf;
}

const TILDE = 0x7e;
const T = 0x54;

/** Appends `[stamp, at]` for every `~T<digits>~` in `bytes`. */
export function scanStamps(bytes: Uint8Array, at: number, out: [number, number][]): void {
  const n = bytes.length;
  for (let i = 0; i + 3 < n; i++) {
    if (bytes[i] !== TILDE || bytes[i + 1] !== T) continue;
    let v = 0;
    let j = i + 2;
    while (j < n && bytes[j]! >= 0x30 && bytes[j]! <= 0x39) {
      v = v * 10 + (bytes[j]! - 0x30);
      j++;
    }
    if (j > i + 2 && j < n && bytes[j] === TILDE) {
      out.push([v, at]);
      i = j;
    }
  }
}
