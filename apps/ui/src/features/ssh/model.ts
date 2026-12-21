import type { PromptAnswer, PromptView } from "../../protocol/tauri";
import { fingerprintsMatch } from "../../protocol/tauri";

/** FIFO of askpass prompts: ssh asks one at a time per connection, several hosts may ask. */
export function enqueuePrompt(queue: PromptView[], p: PromptView): PromptView[] {
  return queue.some((q) => q.id === p.id) ? queue : [...queue, p];
}

export function removePrompt(queue: PromptView[], id: number): PromptView[] {
  return queue.filter((q) => q.id !== id);
}

/**
 * The answer the dialog may send. Host keys accept only through the explicit Accept button
 * (never from typed text); other prompts only send what was typed.
 */
export function answerFor(p: PromptView, action: "accept" | "cancel", typed: string, remember: boolean): PromptAnswer {
  if (action === "cancel") return { type: "cancel" };
  if (p.kind.type === "host_key") return { type: "accept_host_key" };
  if (p.kind.type === "confirm") return { type: "confirm" };
  // A notice takes no answer; "OK" only dismisses it (ssh withdraws it when done anyway).
  if (p.kind.type === "notice") return { type: "cancel" };
  return { type: "secret", value: typed, remember: remember && p.rememberable };
}

/** Host-key dialog state: "unchecked" until the user pastes the expected fingerprint. */
export function hostKeyCheck(p: PromptView, pasted: string): "unchecked" | "match" | "mismatch" {
  if (p.kind.type !== "host_key" || pasted.trim() === "") return "unchecked";
  return fingerprintsMatch(p.kind.fingerprint, pasted) ? "match" : "mismatch";
}

/** Whether the primary button may be pressed: never for a host key the user's paste contradicts. */
export function canAccept(p: PromptView, pasted: string): boolean {
  return hostKeyCheck(p, pasted) !== "mismatch";
}

export function promptTitle(p: PromptView): string {
  switch (p.kind.type) {
    case "host_key":
      return `Unknown host key for ${p.host}`;
    case "passphrase":
      return `Key passphrase for ${p.host}`;
    case "password":
      return `Password for ${p.host}`;
    case "code":
      return `Verification code for ${p.host}`;
    case "confirm":
      return `${p.host} asks for confirmation`;
    case "notice":
      return `${p.host}: action needed`;
    case "other":
      return `${p.host} asks`;
  }
}
