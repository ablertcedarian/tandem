import type { ClientMsg, ItemKind, ItemSnapshot, ServerMsg, ThreadSnapshot } from "../gen/proto";
import { encodeId, idBytesFromParts } from "../lib/ids";
import { utf8Length } from "../lib/utf8";
import type { Link, LinkEvents } from "../protocol/client";

/**
 * A scripted in-page daemon for benches and the Playwright smoke test (SPEC §13 `bench/ui`).
 * Its replies are encoded as real L3 payloads and pushed through the decode worker, so the
 * measured path is the production one from bytes to pixels.
 */

const T0 = 1_764_720_000_000;

function mulberry32(seed: number): () => number {
  let a = seed;
  return () => {
    a = (a + 0x6d2b79f5) | 0;
    let t = Math.imul(a ^ (a >>> 15), 1 | a);
    t = (t + Math.imul(t ^ (t >>> 7), 61 | t)) ^ t;
    return ((t ^ (t >>> 14)) >>> 0) / 4294967296;
  };
}

export function syntheticId(n: number): string {
  const rand = new Uint8Array(10);
  new DataView(rand.buffer).setUint32(0, n);
  return encodeId(idBytesFromParts(T0 + n, rand));
}

const WORDS =
  "the agent reads files runs tests and edits code while you watch every token stream into the transcript with markdown lists tables and fenced blocks".split(
    " ",
  );

function sentence(rnd: () => number, words: number): string {
  const out: string[] = [];
  for (let i = 0; i < words; i++) out.push(WORDS[Math.floor(rnd() * WORDS.length)]!);
  const s = out.join(" ");
  return s[0]!.toUpperCase() + s.slice(1) + ".";
}

function assistantText(rnd: () => number, i: number): string {
  const parts = [`### Step ${i}`, sentence(rnd, 12 + Math.floor(rnd() * 30))];
  if (rnd() < 0.4) parts.push(`- ${sentence(rnd, 5)}\n- ${sentence(rnd, 7)}\n- \`item_${i}\` done`);
  if (rnd() < 0.25) parts.push("```rust\nfn main() {\n    println!(\"step " + i + "\");\n}\n```");
  if (rnd() < 0.1) parts.push("| file | lines |\n|---|--:|\n| src/lib.rs | " + Math.floor(rnd() * 500) + " |");
  return parts.join("\n\n");
}

const DEMO_PAGE = `<!doctype html>
<html><head><title>Counter</title><style>body{font:16px system-ui;display:grid;place-items:center;height:100vh;margin:0}button{font-size:20px;padding:8px 16px}</style></head>
<body><div><h1>Counter</h1><button id="b">Clicked 0 times</button></div>
<script>let n=0;b.onclick=()=>{b.textContent="Clicked "+(++n)+" times"};</script></body></html>`;

/** Items that make artifacts (features/artifacts): a page written then edited, a document, an SVG reply. */
function artifactItems(start: number): ItemSnapshot[] {
  const path = "/work/demo/counter.html";
  const make = (i: number, kind: ItemKind, meta: ItemSnapshot["meta"], text = ""): ItemSnapshot => ({
    item_id: syntheticId(900_000 + i),
    ordinal: start + i,
    kind,
    status: "completed",
    meta,
    text,
    text_len: utf8Length(text),
  });
  const svg = 'Here is the diagram:\n\n```svg\n<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 200 80"><rect x="4" y="4" width="80" height="40" rx="6" fill="#6b8afd"/><text x="44" y="29" text-anchor="middle" fill="#fff" font-family="system-ui">daemon</text><path d="M86 24h40" stroke="#333" stroke-width="2"/><rect x="128" y="4" width="68" height="40" rx="6" fill="#2fb380"/><text x="162" y="29" text-anchor="middle" fill="#fff" font-family="system-ui">UI</text></svg>\n```';
  return [
    make(0, "user_message", {}, "Make me a counter page, a short README and a diagram."),
    make(1, "file_change", { tool_name: "Write", paths: [path], input: { file_path: path, content: DEMO_PAGE } }),
    make(2, "file_change", { tool_name: "Edit", paths: [path], input: { file_path: path, old_string: "<h1>Counter</h1>", new_string: "<h1>Counter v2</h1>" } }),
    make(3, "file_change", { tool_name: "Write", paths: ["/work/demo/README.md"], input: { file_path: "/work/demo/README.md", content: "# Counter\n\nA one-button page.\n\n- click it\n- watch the number" } }),
    make(4, "assistant_message", {}, svg),
  ];
}

export function syntheticSnapshot(threadId: string, count: number, seed = 1, artifacts = false): ThreadSnapshot {
  const rnd = mulberry32(seed);
  const kinds: ItemKind[] = ["user_message", "assistant_message", "command", "assistant_message", "file_change", "assistant_message"];
  const items: ItemSnapshot[] = [];
  for (let i = 0; i < count; i++) {
    const kind = kinds[i % kinds.length]!;
    const text =
      kind === "assistant_message"
        ? assistantText(rnd, i)
        : kind === "user_message"
          ? sentence(rnd, 6 + Math.floor(rnd() * 14))
          : kind === "command"
            ? `$ cargo test -p crate_${i}\nrunning ${Math.floor(rnd() * 40)} tests\ntest result: ok`
            : `src/module_${i}.rs | +${Math.floor(rnd() * 30)} -${Math.floor(rnd() * 10)}`;
    items.push({
      item_id: syntheticId(1000 + i),
      ordinal: i,
      kind,
      status: "completed",
      meta: kind === "command" ? { title: "cargo test" } : kind === "file_change" ? { title: `module_${i}.rs` } : {},
      text,
      text_len: utf8Length(text),
    });
  }
  if (artifacts) items.push(...artifactItems(items.length));
  const head = items.length;
  return {
    thread: {
      thread_id: threadId,
      title: `Synthetic thread (${count} items)`,
      status: "idle",
      selection: { harness: { kind: "claude" }, mode: "auto-accept-edits" },
      head_seq: head,
      created_ms: T0,
      updated_ms: T0,
      recap: {
        goal: "Find out why the login page redirects in a loop for some users and ship a fix before Friday's release.",
        state: "The loop came from an expired session cookie that was never cleared; the fix is in src/auth/session.ts with a test. All 214 tests pass, but it has not been tried in Safari.",
        next: "Review the pull request, and say whether old cookies should be cleared for everyone.",
        run_id: syntheticId(1),
        made_ms: T0,
      },
    },
    head_seq: head,
    items,
    open_requests: [],
    queue: [],
    has_more_before: false,
  };
}

function encode(msg: ServerMsg): Uint8Array {
  const body = new TextEncoder().encode(JSON.stringify(msg));
  const out = new Uint8Array(body.length + 1);
  out.set(body, 1);
  return out;
}

export interface SyntheticOptions {
  threadId: string;
  items: number;
  /** Append items that make artifacts (`?artifacts=1`). */
  artifacts?: boolean;
  /** Payload sink: the decode worker's `ingest` in the app. */
  ingest: (payloads: Uint8Array[]) => void;
}

/** Answers Hello, `shell.subscribe` and `subscribe`; everything else is `unimplemented`. */
export class SyntheticDaemon {
  readonly snapshot: ThreadSnapshot;
  #seq: number;
  #nextOrdinal: number;
  #events: LinkEvents | null = null;
  #stream: ReturnType<typeof setInterval> | null = null;

  constructor(readonly opts: SyntheticOptions) {
    this.snapshot = syntheticSnapshot(opts.threadId, opts.items, 1, opts.artifacts);
    this.#seq = this.snapshot.head_seq;
    this.#nextOrdinal = this.snapshot.items.length;
  }

  connector = (events: LinkEvents): Link => {
    this.#events = events;
    setTimeout(() => events.status("open"), 0);
    return { send: (m) => this.#receive(m), close: () => this.stopStream() };
  };

  #push(...msgs: ServerMsg[]): void {
    this.opts.ingest(msgs.map(encode));
  }

  #receive(m: ClientMsg): void {
    if (m.type === "hello") {
      this.#push({
        type: "welcome",
        proto: 1,
        daemon_version: "synthetic",
        daemon_id: "SYNTHETIC",
        caps: [],
        principal: { id: syntheticId(1), kind: "owner", name: "bench" },
        roles: [{ role: "owner" }],
      });
      return;
    }
    const { id, rpc } = m;
    if (rpc.type === "shell.subscribe") {
      this.#push(
        { type: "ok", id, result: { type: "ack" } },
        { type: "shell", gseq: 1, change: { type: "snapshot", threads: [this.snapshot.thread], projects: [] } },
      );
    } else if (rpc.type === "subscribe" && rpc.thread_id === this.opts.threadId) {
      this.#push({ type: "ok", id, result: { type: "subscribed", thread_id: rpc.thread_id, replay: false } }, { type: "snapshot", snapshot: this.snapshot });
    } else if (rpc.type === "item.text") {
      this.#push({ type: "ok", id, result: { type: "item_text", item_id: rpc.item_id, from: rpc.from, text: "", text_len: rpc.from, complete: false } });
    } else {
      this.#push({ type: "err", id, error: { code: "unimplemented", message: `${rpc.type} is not built yet` } });
    }
  }

  /** Streams a new assistant item at `tokensPerSec`, one token per delta, like a live turn. */
  startStream(tokensPerSec = 100, durationMs = 3000): Promise<void> {
    this.stopStream();
    const itemId = syntheticId(900_000 + this.#seq);
    const ordinal = this.#nextOrdinal++;
    const rnd = mulberry32(this.#seq);
    this.#push({
      type: "event",
      thread_id: this.opts.threadId,
      seq: ++this.#seq,
      at_ms: Date.now(),
      event: { type: "item.started", item_id: itemId, ordinal, kind: "assistant_message", meta: {} },
    });
    let offset = 0;
    const started = performance.now();
    return new Promise((resolve) => {
      this.#stream = setInterval(() => {
        const token = (offset === 0 ? "" : rnd() < 0.08 ? "\n\n" : " ") + WORDS[Math.floor(rnd() * WORDS.length)];
        this.#push({ type: "delta", thread_id: this.opts.threadId, item_id: itemId, offset, text: token });
        offset += utf8Length(token);
        if (performance.now() - started >= durationMs) {
          this.stopStream();
          this.#push({
            type: "event",
            thread_id: this.opts.threadId,
            seq: ++this.#seq,
            at_ms: Date.now(),
            event: { type: "item.completed", item_id: itemId, status: "completed", text_len: offset },
          });
          resolve();
        }
      }, 1000 / tokensPerSec);
    });
  }

  stopStream(): void {
    if (this.#stream) clearInterval(this.#stream);
    this.#stream = null;
  }

  get events(): LinkEvents | null {
    return this.#events;
  }
}
