import { createSignal } from "solid-js";
import type { Progress } from "../protocol/tauri";

/** Last connect step per desktop environment, for the connection banner and diagnostics. */
const [progress, setProgress] = createSignal<Record<string, Progress>>({});

export function recordProgress(env: string, p: Progress): void {
  setProgress((all) => ({ ...all, [env]: p }));
}

export function progressOf(env: string): Progress | undefined {
  return progress()[env];
}

const mb = (bytes: number) => `${(bytes / 1e6).toFixed(1)} MB`;

/** One line for a step, e.g. "Uploading the tandem daemon (4.1 of 12.3 MB, 33%)". */
export function describeProgress(p: Progress): string {
  switch (p.step) {
    case "resolving":
      return "Reading your ssh config";
    case "master":
      return p.reused ? "Reusing your ssh connection" : `Connected over ssh (${p.ms} ms)`;
    case "probing":
      return "Checking the machine";
    case "probed":
      return p.have ? "The tandem daemon is already installed" : `Installing the tandem daemon for ${p.target ?? "this machine"}`;
    case "uploading":
      return `Uploading the tandem daemon (${mb(p.bytes)})`;
    case "sent":
      return `Uploading the tandem daemon (${(p.sent / 1e6).toFixed(1)} of ${mb(p.total)}, ${Math.floor((p.sent * 100) / Math.max(p.total, 1))}%)`;
    case "uploaded":
      return `Uploaded the tandem daemon in ${(p.ms / 1000).toFixed(1)} s`;
    case "attaching":
      return "Starting the tandem daemon";
    case "attached":
      return `Connected in ${(p.total_ms / 1000).toFixed(1)} s`;
  }
}
