import { describe, expect, it, vi } from "vitest";
import { directPorts, forwardedPorts, loopbackRedirectPort } from "./ports";

function fakeShell(taken: number[] = []) {
  const calls: string[] = [];
  let next = 40_000;
  return {
    calls,
    backend: {
      open: vi.fn(async (port: number, local: "same" | "prefer") => {
        calls.push(`open ${port} ${local}`);
        if (taken.includes(port)) {
          if (local === "same") throw new Error(`local port ${port} is in use on this machine`);
          return next++;
        }
        return port;
      }),
      close: vi.fn(async (port: number) => void calls.push(`close ${port}`)),
      openExternal: vi.fn(),
    },
  };
}

describe("port access", () => {
  it("reaches direct ports at the daemon's host", async () => {
    const p = directPorts("127.0.0.1");
    expect(p.forwarded).toBe(false);
    expect(await p.reach(5173)).toBe("http://127.0.0.1:5173");
    expect(await directPorts("::1").reach(80)).toBe("http://[::1]:80");
  });

  it("forwards over ssh once per port and closes on release", async () => {
    const { backend, calls } = fakeShell([3000]);
    const p = forwardedPorts(backend);
    expect(p.forwarded).toBe(true);
    // Concurrent clicks share one forward; a port taken here falls back to another one.
    const [a, b] = await Promise.all([p.reach(3000), p.reach(3000)]);
    expect(a).toBe("http://localhost:40000");
    expect(b).toBe(a);
    expect(await p.reach(5173)).toBe("http://localhost:5173");
    expect(calls).toEqual(["open 3000 prefer", "open 5173 prefer"]);
    expect([...p.open()]).toEqual([
      [3000, 40000],
      [5173, 5173],
    ]);
    await p.release(3000);
    await p.release(3000);
    expect(calls.at(-1)).toBe("close 3000");
    expect(calls.filter((c) => c.startsWith("close"))).toHaveLength(1);
    p.openExternal("http://localhost:5173/");
    expect(backend.openExternal).toHaveBeenCalledWith("http://localhost:5173/");
  });

  it("drops forwards of stopped servers but keeps an OAuth redirect until released", async () => {
    const { backend, calls } = fakeShell();
    const p = forwardedPorts(backend);
    await p.reach(8080);
    await p.reach(43117, { samePort: true });
    expect(calls).toContain("open 43117 same");
    p.sync([]);
    await Promise.resolve();
    expect(calls).toContain("close 8080");
    expect(calls).not.toContain("close 43117");
    expect(p.open().has(43117)).toBe(true);
    await p.release(43117);
    expect(calls.at(-1)).toBe("close 43117");
  });

  it("an OAuth redirect needs its own port number", async () => {
    const { backend } = fakeShell([43117]);
    const p = forwardedPorts(backend);
    await expect(p.reach(43117, { samePort: true })).rejects.toThrow("in use");
    expect(p.open().size).toBe(0);
  });

  it("asks the shell again after the connection closed (forwards died with it)", async () => {
    const { backend, calls } = fakeShell();
    const p = forwardedPorts(backend);
    expect(await p.reach(5173)).toBe("http://localhost:5173");
    p.reset();
    expect(p.open().size).toBe(0);
    expect(await p.reach(5173)).toBe("http://localhost:5173");
    expect(calls).toEqual(["open 5173 prefer", "open 5173 prefer"]);
    // A forward the shell still holds after a reset is still closed on release, once.
    p.reset();
    await p.release(5173);
    await p.release(5173);
    expect(calls.filter((c) => c === "close 5173")).toHaveLength(1);
  });

  it("a samePort reach never joins or reuses a fallback forward", async () => {
    let resolvePrefer!: (n: number) => void;
    const calls: string[] = [];
    const backend = {
      open: vi.fn((port: number, local: "same" | "prefer") => {
        calls.push(`open ${port} ${local}`);
        if (local === "prefer") return new Promise<number>((r) => (resolvePrefer = r));
        return Promise.reject(new Error(`local port ${port} is in use on this machine`));
      }),
      close: vi.fn(async () => {}),
      openExternal: vi.fn(),
    };
    const p = forwardedPorts(backend);
    const dev = p.reach(43117);
    const oauth = p.reach(43117, { samePort: true });
    resolvePrefer(40001);
    expect(await dev).toBe("http://localhost:40001");
    await expect(oauth).rejects.toThrow("in use");
    expect(calls).toEqual(["open 43117 prefer", "open 43117 same"]);
    // A shell answering with another port for "same" is refused too.
    const lying = forwardedPorts({ ...backend, open: vi.fn(async () => 40002) });
    await expect(lying.reach(8000, { samePort: true })).rejects.toThrow("in use");
  });

  it("finds the loopback redirect port in an authorization URL", () => {
    const url = (redirect: string) => `https://auth.example.com/authorize?client_id=x&redirect_uri=${encodeURIComponent(redirect)}&state=s`;
    expect(loopbackRedirectPort(url("http://127.0.0.1:43117/oauth/callback"))).toBe(43117);
    expect(loopbackRedirectPort(url("http://localhost:9/oauth/callback"))).toBe(9);
    expect(loopbackRedirectPort(url("https://relay.example.com/oauth/cb"))).toBeNull();
    expect(loopbackRedirectPort(url("http://10.0.0.2:80/cb"))).toBeNull();
    expect(loopbackRedirectPort("https://auth.example.com/authorize")).toBeNull();
    expect(loopbackRedirectPort("not a url")).toBeNull();
    expect(loopbackRedirectPort(null)).toBeNull();
  });
});
