import { describe, expect, it } from "vitest";
import {
  buildAdd,
  callbackLooksValid,
  describeTransport,
  emptyAddForm,
  importHasChanges,
  looksLikeLiteralSecret,
  normalizeName,
  parseVars,
  scopeLabel,
  secretNameError,
  splitArgs,
  statusLabel, secretGroups } from "./model";

describe("mcp model", () => {
  it("splits command lines like a shell", () => {
    expect(splitArgs(`npx -y "@scope/my server" 'a b' c\\ d`)).toEqual(["npx", "-y", "@scope/my server", "a b", "c d"]);
    expect(splitArgs(`  x   ""  `)).toEqual(["x", ""]);
    expect(() => splitArgs(`x "open`)).toThrow(/unclosed/);
  });

  it("parses env and header lines", () => {
    expect(parseVars("A=1\n# c\n\nB = two=2", "env")).toEqual({
      vars: [
        { name: "A", value: "1" },
        { name: "B", value: "two=2" },
      ],
      errors: [],
    });
    expect(parseVars("X-Api-Key: ${secret:k}", "header").vars).toEqual([{ name: "X-Api-Key", value: "${secret:k}" }]);
    expect(parseVars("=x\nbad name=1", "env").errors).toHaveLength(2);
  });

  it("normalizes names like the daemon", () => {
    expect(normalizeName("My Server!")).toBe("my_server");
    expect(normalizeName("Linear")).toBe("linear");
    expect(normalizeName("  __ ")).toBe("server");
    expect(normalizeName("a--b")).toBe("a--b");
  });

  it("flags literal secrets but not references", () => {
    expect(looksLikeLiteralSecret({ name: "GITHUB_TOKEN", value: "ghp_x" }, false)).toBe(true);
    expect(looksLikeLiteralSecret({ name: "GITHUB_TOKEN", value: "${secret:gh}" }, false)).toBe(false);
    expect(looksLikeLiteralSecret({ name: "MODE", value: "fast" }, false)).toBe(false);
    expect(looksLikeLiteralSecret({ name: "X", value: "abcdefghij0123456789abcdef" }, false)).toBe(true);
    expect(looksLikeLiteralSecret({ name: "Accept", value: "text/plain" }, true)).toBe(true);
  });

  it("builds mcp.add calls", () => {
    const stdio = buildAdd({
      ...emptyAddForm(),
      name: "Docs",
      kind: "stdio",
      command: "uvx docs-mcp --port 0",
      vars: "API_KEY=${secret:docs/key}",
    });
    expect(stdio).toEqual({
      rpc: {
        type: "mcp.add",
        name: "docs",
        scope: { type: "global" },
        transport: { type: "stdio", command: "uvx", args: ["docs-mcp", "--port", "0"], env: [{ name: "API_KEY", value: "${secret:docs/key}" }] },
      },
    });
    const http = buildAdd({ ...emptyAddForm(), name: "linear", url: "https://mcp.linear.app/mcp", scope: "P1" });
    expect(http).toMatchObject({ rpc: { scope: { type: "project", project_id: "P1" }, transport: { type: "http", url: "https://mcp.linear.app/mcp" } } });
    expect(buildAdd({ ...emptyAddForm(), name: "x", url: "http://example.com/mcp" })).toEqual({ error: "Remote servers must use https." });
    expect("rpc" in buildAdd({ ...emptyAddForm(), name: "x", url: "http://127.0.0.1:9/mcp" })).toBe(true);
    expect(buildAdd({ ...emptyAddForm(), name: "tandem", url: "https://a/" })).toHaveProperty("error");
    expect(buildAdd({ ...emptyAddForm(), name: "" })).toHaveProperty("error");
    expect(buildAdd({ ...emptyAddForm(), name: "x", kind: "stdio", command: "run", vars: "SERVICE_TOKEN=abc" })).toHaveProperty(
      "error",
      expect.stringContaining("SERVICE_TOKEN"),
    );
    expect(buildAdd({ ...emptyAddForm(), name: "x", kind: "stdio", command: "" })).toHaveProperty("error");
  });

  it("labels and describes servers", () => {
    expect(statusLabel("needs_sign_in")).toBe("sign-in needed");
    expect(describeTransport({ type: "stdio", command: "node", args: ["my server.js"] })).toBe('node "my server.js"');
    expect(describeTransport({ type: "http", url: "https://a/mcp" })).toBe("https://a/mcp");
    const projects = [{ project_id: "P1", name: "web", path: "/w", created_ms: 0 }];
    expect(scopeLabel({ type: "global" }, projects)).toBe("all projects");
    expect(scopeLabel({ type: "project", project_id: "P1" }, projects)).toBe("web");
  });

  it("checks pasted callbacks and secret names", () => {
    expect(callbackLooksValid("http://127.0.0.1:4100/oauth/callback?code=abc&state=t.n")).toBe(true);
    expect(callbackLooksValid("code=abc&state=t.n")).toBe(true);
    expect(callbackLooksValid("http://127.0.0.1:4100/oauth/callback?error=access_denied&state=s")).toBe(true);
    expect(callbackLooksValid("http://127.0.0.1:4100/oauth/callback?code=abc")).toBe(false);
    expect(callbackLooksValid("")).toBe(false);
    expect(secretNameError("github/token")).toBeNull();
    expect(secretNameError("oauth/x")).toMatch(/reserved/);
    expect(secretNameError("a b")).toMatch(/letters/);
    expect(secretNameError("")).toMatch(/name/);
  });

  it("knows when an import has something to apply", () => {
    expect(importHasChanges({ added: [], updated: [], skipped: [{ name: "a", reason: "r" }], needs_trust: [] })).toBe(false);
    expect(importHasChanges({ added: [], updated: [], skipped: [], needs_trust: ["repo"] })).toBe(true);
  });
});

describe("oauthClientSecrets", async () => {
  const { emptyAddForm, oauthClientSecrets } = await import("./model");
  it("names the manual-client secrets the daemon reads, only for HTTP servers with an id", () => {
    const f = { ...emptyAddForm(), name: "slack", url: "https://mcp.slack.com/mcp", clientId: " 123.456 ", clientSecret: "s3" };
    expect(oauthClientSecrets(f)).toEqual([
      { name: "mcp/global/slack/client_id", value: "123.456" },
      { name: "mcp/global/slack/client_secret", value: "s3" },
    ]);
    expect(oauthClientSecrets({ ...f, scope: "P1", clientSecret: "" })).toEqual([{ name: "mcp/P1/slack/client_id", value: "123.456" }]);
    expect(oauthClientSecrets({ ...f, clientId: "" })).toEqual([]);
    expect(oauthClientSecrets({ ...f, kind: "stdio" })).toEqual([]);
  });
});

describe("secretGroups", () => {
  const day = () => "1/2/2027";
  it("groups stored tokens and says who uses them", () => {
    const g = secretGroups(
      [
        { name: "DEPLOY_TOKEN", kind: "secret" },
        { name: "mcp/global/stats/header/x-api-key", kind: "secret", used_by: ["stats"] },
        { name: "mcp/global/Chat/client_id", kind: "oauth_client" },
        { name: "mcp/global/chat/client_secret", kind: "oauth_client", used_by: ["chat"] },
        { name: "oauth-client/00ff", kind: "oauth_client", used_by: ["linear"] },
        { name: "oauth/global/linear", kind: "sign_in", used_by: ["linear"] },
        { name: "oauth/global/old", kind: "sign_in", expires_ms: 1 },
      ],
      day,
    );
    expect(g.map((x) => [x.title, x.rows.map((r) => `${r.title} | ${r.detail} | ${r.deletable} ${r.unused}`)])).toEqual([
      ["Keys and secrets", ["DEPLOY_TOKEN | agents can ask for it | true false", "stats: x-api-key | used by stats | true false"]],
      ["Signed-in servers", ["linear | stays signed in | false false", "old | ends 1/2/2027 · its server is gone | false true"]],
      [
        "App credentials",
        [
          "Chat | client ID · not used now | true true",
          "chat | client secret · used by chat | true false",
          "linear | registered automatically at sign-in · used by linear | false false",
        ],
      ],
    ]);
    expect(secretGroups([])).toEqual([]);
  });
});
