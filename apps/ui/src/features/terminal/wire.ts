import type { PtyExitStatus } from "../../gen/proto";

/**
 * PTY channel messages (crates/tandem-proto/src/pty_wire.rs): one tag byte, then the body.
 * The daemon sends output, screen snapshots (on attach and after skipping output for a slow
 * viewer), resizes by other viewers and the exit status; the client sends input.
 */
export const OUTPUT = 0;
export const SNAPSHOT = 1;
export const RESIZE = 2;
export const EXIT = 3;

export type PtyMessage =
  | { type: "output"; data: Uint8Array }
  | { type: "snapshot"; cols: number; rows: number; vt: Uint8Array }
  | { type: "resize"; cols: number; rows: number }
  | { type: "exit"; status: PtyExitStatus };

export class PtyWireError extends Error {
  override name = "PtyWireError";
}

function size(b: Uint8Array): [number, number] {
  if (b.length < 5) throw new PtyWireError("truncated PTY message");
  const v = new DataView(b.buffer, b.byteOffset, b.byteLength);
  return [v.getUint16(1), v.getUint16(3)];
}

export function decodePty(b: Uint8Array): PtyMessage {
  if (b.length === 0) throw new PtyWireError("empty PTY message");
  switch (b[0]) {
    case OUTPUT:
      return { type: "output", data: b.subarray(1) };
    case SNAPSHOT: {
      const [cols, rows] = size(b);
      return { type: "snapshot", cols, rows, vt: b.subarray(5) };
    }
    case RESIZE: {
      const [cols, rows] = size(b);
      return { type: "resize", cols, rows };
    }
    case EXIT:
      return { type: "exit", status: JSON.parse(new TextDecoder().decode(b.subarray(1))) as PtyExitStatus };
    default:
      throw new PtyWireError(`unknown PTY message tag ${b[0]}`);
  }
}

const encoder = new TextEncoder();

/** Keystrokes or a paste, as one channel message. */
export function encodeInput(data: string | Uint8Array): Uint8Array {
  const body = typeof data === "string" ? encoder.encode(data) : data;
  const out = new Uint8Array(body.length + 1);
  out[0] = OUTPUT;
  out.set(body, 1);
  return out;
}

export function exitText(s: PtyExitStatus): string {
  if (s.signal != null) return `terminated by signal ${s.signal}`;
  if (s.code != null) return `exited with code ${s.code}`;
  return "exited";
}
