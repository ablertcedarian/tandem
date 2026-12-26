import { afterEach, describe, expect, it } from "vitest";
import { describeArg, describeUncaught, desktopLog, type LogLevel, logRpcFailure, rateLimited, setDesktopLogSink, uncaughtLevel } from "./desktoplog";

afterEach(() => setDesktopLogSink(null));

describe("desktop log", () => {
  it("is a no-op until installed", () => {
    // Outside Tauri nothing is installed: these must not throw or send anything.
    desktopLog("error", "x");
    logRpcFailure("env", "thread.list", { code: "internal", message: "boom" });
  });

  it("logs failed RPCs by method and error only", () => {
    const lines: [LogLevel, string][] = [];
    setDesktopLogSink((level, message) => lines.push([level, message]));
    logRpcFailure("e1", "thread.history", { code: "not_found", message: "no such thread", trace_id: "t9" });
    logRpcFailure("e1", "pty.open", { code: "unimplemented", message: "nope" });
    expect(lines).toEqual([
      ["warn", "[e1] rpc thread.history failed: not_found: no such thread (trace t9)"],
      ["info", "[e1] rpc pty.open failed: unimplemented: nope"],
    ]);
  });

  it("reduces objects to their type name so payloads never reach the file", () => {
    expect(describeArg("text")).toBe("text");
    expect(describeArg(42)).toBe("42");
    expect(describeArg(undefined)).toBe("undefined");
    expect(describeArg({ token: "secret" })).toBe("[Object]");
    expect(describeArg(["secret"])).toBe("[Array]");
    expect(describeArg(new Uint8Array([1]))).toBe("[Uint8Array]");
    const e = new TypeError("bad");
    expect(describeArg(e)).toContain("bad");
    expect(describeArg("x".repeat(5000)).length).toBe(4001);
  });

  it("drops lines past the burst and says how many", () => {
    const lines: string[] = [];
    let t = 0;
    const log = rateLimited((_l, m) => lines.push(m), () => t, 2, 1000);
    for (const m of ["a", "b", "c", "d"]) log("warn", m);
    t = 1000;
    log("warn", "e");
    expect(lines).toEqual(["a", "b", "(2 webview log lines dropped)", "e"]);
  });

  it("names an uncaught error that carries no error value by the event's message", () => {
    const loop = { error: null, message: "ResizeObserver loop completed with undelivered notifications.", filename: "tauri://localhost/e/x", lineno: 0, colno: 0 };
    expect(describeUncaught(loop)).toBe("uncaught: ResizeObserver loop completed with undelivered notifications. at tauri://localhost/e/x:0:0");
    expect(describeUncaught({ message: "Script error." })).toBe("uncaught: Script error.");
    expect(describeUncaught({ error: null, message: "" })).toBe("uncaught: null");
    expect(describeUncaught({ error: "thrown text", message: "Uncaught thrown text", filename: "a.js", lineno: 3, colno: 7 })).toBe("uncaught: thrown text at a.js:3:7");
    const line = describeUncaught({ error: new Error("bad"), message: "Uncaught Error: bad", filename: "a.js", lineno: 3, colno: 7 });
    expect(line).toContain("bad");
    expect(line).not.toContain(" at a.js:3:7");
  });

  it("logs a ResizeObserver loop notice as information and everything else uncaught as an error", () => {
    expect(uncaughtLevel({ error: null, message: "ResizeObserver loop completed with undelivered notifications." })).toBe("info");
    expect(uncaughtLevel({ error: null, message: "Script error." })).toBe("error");
    expect(uncaughtLevel({ error: null, message: "" })).toBe("error");
    expect(uncaughtLevel({ error: new Error("ResizeObserver loop"), message: "ResizeObserver loop" })).toBe("error");
  });
});
