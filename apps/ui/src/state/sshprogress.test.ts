import { describe, expect, it } from "vitest";
import { describeProgress } from "./sshprogress";

describe("describeProgress", () => {
  it("names the upload and how far it got", () => {
    expect(describeProgress({ step: "uploading", bytes: 12_300_000 })).toBe("Uploading the tandem daemon (12.3 MB)");
    expect(describeProgress({ step: "sent", sent: 4_100_000, total: 12_300_000 })).toBe(
      "Uploading the tandem daemon (4.1 of 12.3 MB, 33%)",
    );
  });

  it("says which step a slow connect is on", () => {
    expect(describeProgress({ step: "probing" })).toBe("Checking the machine");
    expect(describeProgress({ step: "attaching" })).toBe("Starting the tandem daemon");
    expect(describeProgress({ step: "probed", target: "x86_64-unknown-linux-musl", have: false, ms: 5 })).toBe(
      "Installing the tandem daemon for x86_64-unknown-linux-musl",
    );
  });
});
