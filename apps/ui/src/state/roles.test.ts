import { describe, expect, it } from "vitest";
import type { Welcome } from "../gen/proto";
import { displayName, isMe, MAX_NAME, may, roleIn } from "./roles";

const welcome = (kind: Welcome["principal"]["kind"], roles: Welcome["roles"]): Welcome => ({
  proto: 1,
  daemon_version: "0",
  daemon_id: "D",
  caps: [],
  principal: { id: "P1", kind, name: "me" },
  roles,
});

const ch = (code: number) => String.fromCharCode(code);

describe("roles", () => {
  it("owners own every thread; members hold their grants only", () => {
    expect(roleIn(welcome("owner", [{ thread_id: null, role: "owner" }]), "T")).toBe("owner");
    expect(roleIn(welcome("owner_device", []), "T")).toBe("owner");
    const guest = welcome("guest", [
      { thread_id: "T", role: "viewer" },
      { thread_id: "T", role: "driver" },
      { thread_id: "U", role: "approver" },
    ]);
    expect(roleIn(guest, "T")).toBe("driver");
    expect(roleIn(guest, "U")).toBe("approver");
    expect(roleIn(guest, "V")).toBeNull();
    expect(roleIn(null, "T")).toBeNull();
    expect(roleIn(welcome("pending", []), "T")).toBeNull();
  });

  it("mirrors allowed_for", () => {
    expect(may("driver", "prompt")).toBe(true);
    expect(may("driver", "approve")).toBe(false);
    expect(may("approver", "approve")).toBe(true);
    expect(may("approver", "prompt")).toBe(false);
    expect(may("commenter", "comment")).toBe(true);
    expect(may("viewer", "comment")).toBe(false);
    expect(may("viewer", "presence")).toBe(true);
    expect(may(null, "read")).toBe(false);
    expect(may("owner", "manage")).toBe(true);
  });

  it("shows names on one line without bidi or control characters", () => {
    // RLO would flip "exe.txt" to look like "txt.exe"; isolates, marks and newlines go too.
    expect(displayName(`Mallory${ch(0x202e)}txt.exe`)).toBe("Mallory txt.exe");
    expect(displayName(`a${ch(0x2066)}b${ch(0x2069)}c${ch(0x200f)}`)).toBe("a b c");
    expect(displayName("line one\nline two\r\tthree")).toBe("line one line two three");
    expect(displayName(`zero${ch(0x200b)}width${ch(0xfeff)}`)).toBe("zero width");
    expect(displayName(`${ch(0x202a)}${ch(0x202c)}  `)).toBe("someone");
    expect(displayName(null, "guest")).toBe("guest");
    expect(displayName("Zoë 李 🙂")).toBe("Zoë 李 🙂");
    const long = displayName("🙂".repeat(100));
    expect(Array.from(long)).toHaveLength(MAX_NAME);
    expect(long.endsWith("…")).toBe(true);
  });

  it("knows its own messages", () => {
    const w = welcome("guest", []);
    expect(isMe(w, { principal: "P1", kind: "guest" })).toBe(true);
    expect(isMe(w, { principal: "P2", kind: "human" })).toBe(false);
    expect(isMe(null, { principal: "P1", kind: "guest" })).toBe(false);
  });
});
