import { describe, expect, it } from "vitest";
import type { PromptView } from "../../protocol/tauri";
import { answerFor, canAccept, enqueuePrompt, hostKeyCheck, promptTitle, removePrompt } from "./model";

const hostKey: PromptView = {
  id: 1,
  host: "devbox",
  kind: { type: "host_key", fingerprint: "SHA256:abc", key_type: "ED25519" },
  text: "The authenticity of host ...",
  rememberable: false,
};
const password: PromptView = { id: 2, host: "devbox", kind: { type: "password" }, text: "alice@devbox's password:", rememberable: true };
const passphrase: PromptView = { id: 3, host: "gpu", kind: { type: "passphrase" }, text: "Enter passphrase", rememberable: false };

describe("ssh prompts", () => {
  it("queues prompts once, in order", () => {
    let q = enqueuePrompt([], hostKey);
    q = enqueuePrompt(q, password);
    q = enqueuePrompt(q, hostKey);
    expect(q.map((p) => p.id)).toEqual([1, 2]);
    expect(removePrompt(q, 1).map((p) => p.id)).toEqual([2]);
  });

  it("host keys only accept through the button, never typed text", () => {
    expect(answerFor(hostKey, "accept", "yes", false)).toEqual({ type: "accept_host_key" });
    expect(answerFor(hostKey, "cancel", "", false)).toEqual({ type: "cancel" });
    expect(answerFor(password, "accept", "pw", true)).toEqual({ type: "secret", value: "pw", remember: true });
    // Remember is offered for passwords only.
    expect(answerFor(passphrase, "accept", "pp", true)).toEqual({ type: "secret", value: "pp", remember: false });
  });

  it("compares pasted fingerprints", () => {
    expect(hostKeyCheck(hostKey, "")).toBe("unchecked");
    expect(hostKeyCheck(hostKey, "SHA256:abc")).toBe("match");
    expect(hostKeyCheck(hostKey, "SHA256:abd")).toBe("mismatch");
    expect(hostKeyCheck(password, "SHA256:abc")).toBe("unchecked");
  });

  it("refuses to trust a key the pasted fingerprint contradicts", () => {
    expect(canAccept(hostKey, "")).toBe(true);
    expect(canAccept(hostKey, "SHA256:abc")).toBe(true);
    expect(canAccept(hostKey, "SHA256:abd")).toBe(false);
    expect(canAccept(password, "SHA256:abd")).toBe(true);
  });

  it("confirm prompts answer yes, notices only dismiss", () => {
    const confirm: PromptView = { id: 4, host: "devbox", kind: { type: "confirm" }, text: "Allow use of key?", rememberable: false };
    const notice: PromptView = { id: 5, host: "devbox", kind: { type: "notice" }, text: "Confirm user presence", rememberable: false };
    expect(answerFor(confirm, "accept", "", false)).toEqual({ type: "confirm" });
    expect(answerFor(notice, "accept", "", false)).toEqual({ type: "cancel" });
    expect(promptTitle(notice)).toBe("devbox: action needed");
  });

  it("titles name the host alias, not remote text", () => {
    expect(promptTitle(hostKey)).toBe("Unknown host key for devbox");
    expect(promptTitle(password)).toBe("Password for devbox");
  });
});
