import { describe, expect, it } from "vitest";
import type { DeviceRecord } from "../../gen/proto";
import { ago, normalizeSas, sortDevices, upsertDevice } from "./model";

describe("devices", () => {
  it("normalizes the typed code like the daemon", () => {
    expect(normalizeSas("ab12cd")).toBe("AB12CD");
    expect(normalizeSas("ab1-2cd")).toBe("AB12CD");
    expect(normalizeSas("O0IL1Z")).toBe("00111Z");
    expect(normalizeSas("ABC12")).toBeNull();
    expect(normalizeSas("ABC12U")).toBeNull(); // U is not in the alphabet
    expect(normalizeSas("")).toBeNull();
  });

  it("puts your devices first, newest first", () => {
    const d = (id: string, kind: DeviceRecord["principal"]["kind"], created: number): DeviceRecord => ({
      device_id: id,
      principal: { id, kind, name: id },
      info: { name: id, kind: "phone", platform: "ios" },
      key_fingerprint: "f",
      created_ms: created,
      online: false,
    });
    const list = sortDevices([d("g", "guest", 3), d("o1", "owner_device", 1), d("m", "member", 2), d("o2", "owner_device", 2)]);
    expect(list.map((x) => x.device_id)).toEqual(["o2", "o1", "m", "g"]);
    expect(upsertDevice(list, { ...d("g", "guest", 3), online: true }).find((x) => x.device_id === "g")?.online).toBe(true);
    expect(upsertDevice(list, d("o3", "owner_device", 9))[0]!.device_id).toBe("o3");
  });

  it("says when a device was seen", () => {
    expect(ago(null, 0)).toBe("never");
    expect(ago(0, 30_000)).toBe("just now");
    expect(ago(0, 5 * 60_000)).toBe("5 min ago");
    expect(ago(0, 3 * 3600_000)).toBe("3 h ago");
    expect(ago(0, 2 * 86400_000)).toBe("2 days ago");
  });
});
