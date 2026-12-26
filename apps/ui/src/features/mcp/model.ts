import type { EnvVar, McpImportReport, McpScope, McpSecretInfo, McpServerInfo, McpStatus, McpTransport, ProjectInfo, Rpc } from "../../gen/proto";

/**
 * Pure helpers behind the MCP settings page (SPEC §7): turning the add form into an `mcp.add`
 * call, labels, and the import review. The daemon validates again; these only catch mistakes
 * before a round trip and keep secrets out of the registry by steering users to `${secret:...}`.
 */

/** Splits a command line like a POSIX shell would for words: quotes and backslashes, no expansion. */
export function splitArgs(line: string): string[] {
  const out: string[] = [];
  let cur = "";
  let have = false;
  let quote: '"' | "'" | null = null;
  for (let i = 0; i < line.length; i++) {
    const c = line.charAt(i);
    if (quote === "'") {
      if (c === "'") quote = null;
      else cur += c;
    } else if (quote === '"') {
      if (c === '"') quote = null;
      else if (c === "\\" && i + 1 < line.length && '"\\$`'.includes(line.charAt(i + 1))) cur += line.charAt(++i);
      else cur += c;
    } else if (c === "'" || c === '"') {
      quote = c;
      have = true;
    } else if (c === "\\" && i + 1 < line.length) {
      cur += line.charAt(++i);
      have = true;
    } else if (/\s/.test(c)) {
      if (have) out.push(cur);
      cur = "";
      have = false;
    } else {
      cur += c;
      have = true;
    }
  }
  if (quote) throw new Error("unclosed quote in command");
  if (have) out.push(cur);
  return out;
}

const NAME_RE = /^[A-Za-z_][A-Za-z0-9_-]*$/;

/** `NAME=value` per line (env vars for stdio, `Header: value` or `Header=value` for HTTP). */
export function parseVars(text: string, kind: "env" | "header"): { vars: EnvVar[]; errors: string[] } {
  const vars: EnvVar[] = [];
  const errors: string[] = [];
  text.split("\n").forEach((raw, i) => {
    const line = raw.trim();
    if (!line || line.startsWith("#")) return;
    const sep = kind === "header" ? line.search(/[:=]/) : line.indexOf("=");
    const name = sep > 0 ? line.slice(0, sep).trim() : "";
    if (!name || !NAME_RE.test(name)) {
      errors.push(`line ${i + 1}: expected ${kind === "env" ? "NAME=value" : "Header: value"}`);
      return;
    }
    vars.push({ name, value: line.slice(sep + 1).trim() });
  });
  return { vars, errors };
}

/** Mirrors the daemon's normalization (`crates/tandemd/src/mcp/mod.rs` `normalize_name`). */
export function normalizeName(name: string): string {
  let out = "";
  for (const ch of name.trim().toLowerCase()) {
    const c = /[a-z0-9_-]/.test(ch) ? ch : "_";
    if (c === "_" && out.endsWith("_")) continue;
    out += c;
  }
  out = out.replace(/^_+|_+$/g, "");
  return out || "server";
}

export interface AddForm {
  name: string;
  kind: "stdio" | "http";
  command: string;
  url: string;
  /** Env lines for stdio, header lines for HTTP. */
  vars: string;
  /** "global" or a project id. */
  scope: string;
  /** A pre-registered OAuth client, for servers without dynamic registration (Slack). */
  clientId: string;
  clientSecret: string;
}

export function emptyAddForm(): AddForm {
  return { name: "", kind: "http", command: "", url: "", vars: "", scope: "global", clientId: "", clientSecret: "" };
}

/**
 * Secret-store entries the daemon's OAuth flow reads as a manual client
 * (`mcp/<scope tag>/<name>/client_id`, `.../client_secret`), for an HTTP server with one.
 */
export function oauthClientSecrets(f: AddForm): { name: string; value: string }[] {
  const id = f.clientId.trim();
  if (f.kind !== "http" || !id) return [];
  const base = `mcp/${f.scope === "global" ? "global" : f.scope}/${f.name.trim()}`;
  const out = [{ name: `${base}/client_id`, value: id }];
  if (f.clientSecret.trim()) out.push({ name: `${base}/client_secret`, value: f.clientSecret.trim() });
  return out;
}

export function scopeOf(value: string): McpScope {
  return value === "global" ? { type: "global" } : { type: "project", project_id: value };
}

const SECRET_HINTS = ["KEY", "TOKEN", "SECRET", "PASSWORD", "PASSWD", "AUTH", "CREDENTIAL", "COOKIE", "SESSION", "PRIVATE", "DSN"];

/**
 * Values that look like a pasted credential rather than a reference. Mirrors the daemon's check
 * (`crates/tandemd/src/mcp/registry.rs` `looks_secret`): any literal header value, env names with
 * a credential hint, and long key-shaped literals.
 */
export function looksLikeLiteralSecret(v: EnvVar, isHeader: boolean): boolean {
  if (v.value.includes("${")) return false;
  if (isHeader) return true;
  const n = v.name.toUpperCase();
  if (SECRET_HINTS.some((h) => n.includes(h))) return true;
  return v.value.length >= 24 && !/[/ ]/.test(v.value) && /\d/.test(v.value) && /[A-Za-z]/.test(v.value);
}

export function buildAdd(form: AddForm): { rpc: Extract<Rpc, { type: "mcp.add" }> } | { error: string } {
  if (!form.name.trim()) return { error: "Give the server a name." };
  const name = normalizeName(form.name);
  if (name === "tandem") return { error: '"tandem" is reserved for tandem\'s own tools.' };
  const { vars, errors } = parseVars(form.vars, form.kind === "stdio" ? "env" : "header");
  if (errors.length) return { error: errors.join("; ") };
  const literal = vars.find((v) => looksLikeLiteralSecret(v, form.kind === "http"));
  if (literal) {
    return {
      error: `${literal.name} looks like a secret. Store it under "Secrets" and use \${secret:NAME} here.`,
    };
  }
  let transport: McpTransport;
  if (form.kind === "stdio") {
    let argv: string[];
    try {
      argv = splitArgs(form.command);
    } catch (e) {
      return { error: (e as Error).message };
    }
    const [command, ...args] = argv;
    if (command === undefined) return { error: "Enter the command that starts the server." };
    transport = { type: "stdio", command, args, env: vars };
  } else {
    let url: URL;
    try {
      url = new URL(form.url.trim());
    } catch {
      return { error: "Enter the server's URL." };
    }
    const loopback = ["127.0.0.1", "localhost", "[::1]"].includes(url.hostname);
    if (url.protocol !== "https:" && !(url.protocol === "http:" && loopback)) {
      return { error: "Remote servers must use https." };
    }
    transport = { type: "http", url: url.toString(), headers: vars };
  }
  return { rpc: { type: "mcp.add", name, scope: scopeOf(form.scope), transport } };
}

export function statusLabel(s: McpStatus): string {
  switch (s) {
    case "connected":
      return "connected";
    case "needs_sign_in":
      return "sign-in needed";
    case "disconnected":
      return "idle";
    case "error":
      return "error";
    case "disabled":
      return "disabled";
  }
}

/** CSS class for the status badge, reusing the thread status palette. */
export function statusClass(s: McpStatus): string {
  return s === "connected" ? "status-running" : s === "needs_sign_in" ? "status-waiting" : s === "error" ? "status-error" : "";
}

export function describeTransport(t: McpTransport): string {
  if (t.type === "http") return t.url;
  return [t.command, ...(t.args ?? [])].map((a) => (/[\s"'\\]/.test(a) ? JSON.stringify(a) : a)).join(" ");
}

export function scopeLabel(scope: McpScope, projects: readonly ProjectInfo[]): string {
  if (scope.type === "global") return "all projects";
  return projects.find((p) => p.project_id === scope.project_id)?.name ?? "one project";
}

/** Servers only an http transport can sign in to; stdio servers take secrets instead. */
/** HTTP servers offer sign-in when refused, and before first use so OAuth can happen up front. */
export function canSignIn(s: McpServerInfo): boolean {
  return s.transport.type === "http" && s.status === "needs_sign_in";
}

/** Whether a dry run found anything to apply or to trust. */
export function importHasChanges(r: McpImportReport): boolean {
  return r.added.length + r.updated.length + r.needs_trust.length > 0;
}

/** The URL the browser ended on (or the bare query) must carry a code or an error. */
export function callbackLooksValid(text: string): boolean {
  const t = text.trim();
  if (!t) return false;
  const q = t.includes("?") ? t.slice(t.indexOf("?") + 1) : t;
  const params = new URLSearchParams(q.split("#")[0]);
  return params.has("state") && (params.has("code") || params.has("error"));
}

/** Secret names the daemon accepts (`mcp.secret_set`; `oauth` names are reserved for tokens). */
export function secretNameError(name: string): string | null {
  if (!name) return "Enter a name.";
  if (name.length > 200 || !/^[A-Za-z0-9_./-]+$/.test(name)) return "Use letters, digits and _ . / -";
  if (name.startsWith("oauth")) return 'Names starting with "oauth" are reserved for sign-in tokens.';
  return null;
}

export interface SecretRow {
  name: string;
  title: string;
  detail: string;
  /** The user can delete it by name; sign-ins and automatic registrations are the daemon's. */
  deletable: boolean;
  /** No server uses it and agents cannot ask for it. */
  unused: boolean;
}

export interface SecretGroup {
  title: string;
  rows: SecretRow[];
}

/** `mcp/<scope>/<server>/<rest>` split up; null for other names. */
function serverSecret(name: string): { server: string; rest: string } | null {
  const [ns, scope, server, ...rest] = name.split("/");
  return ns === "mcp" && scope && server && rest.length ? { server, rest: rest.join("/") } : null;
}

/** The stored tokens as the page lists them, grouped by what they are for. */
export function secretGroups(secrets: readonly McpSecretInfo[], day: (ms: number) => string = (ms) => new Date(ms).toLocaleDateString()): SecretGroup[] {
  const row = (s: McpSecretInfo): SecretRow => {
    const users = s.used_by ?? [];
    const own = serverSecret(s.name);
    const by = users.length ? `used by ${users.join(", ")}` : null;
    if (s.kind === "sign_in") {
      const life = s.expires_ms != null ? `ends ${day(s.expires_ms)}` : "stays signed in";
      return {
        name: s.name,
        title: users[0] ?? s.name.split("/").slice(2).join("/"),
        detail: users.length ? life : `${life} · its server is gone`,
        deletable: false,
        unused: users.length === 0,
      };
    }
    if (s.kind === "oauth_client") {
      const what = !own ? "registered automatically at sign-in" : own.rest === "client_id" ? "client ID" : "client secret";
      return {
        name: s.name,
        title: users[0] ?? own?.server ?? "Older sign-in",
        detail: `${what} · ${by ?? "not used now"}`,
        deletable: !!own,
        unused: users.length === 0,
      };
    }
    return {
      name: s.name,
      title: own ? `${own.server}: ${own.rest.replace(/^(env|header)\//, "")}` : s.name,
      detail: by ?? (own ? "not used now" : "agents can ask for it"),
      deletable: true,
      unused: users.length === 0 && own !== null,
    };
  };
  const group = (title: string, kind: McpSecretInfo["kind"]): SecretGroup => ({ title, rows: secrets.filter((s) => s.kind === kind).map(row) });
  return [group("Keys and secrets", "secret"), group("Signed-in servers", "sign_in"), group("App credentials", "oauth_client")].filter((g) => g.rows.length > 0);
}
