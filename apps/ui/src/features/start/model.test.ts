import { describe, expect, it } from "vitest";
import { pickEnv } from "./model";

describe("pickEnv", () => {
  const envs = [
    { id: "local", connected: true },
    { id: "box", connected: true },
    { id: "old", connected: false },
  ];
  it("prefers the machine last used while it is connected", () => {
    expect(pickEnv(envs, "box")?.id).toBe("box");
  });
  it("falls back to the first connected machine", () => {
    expect(pickEnv(envs, "old")?.id).toBe("local");
    expect(pickEnv(envs, null)?.id).toBe("local");
    expect(pickEnv([{ id: "x", connected: false }], "x")).toBeNull();
  });
});
