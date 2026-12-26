import { type Accessor, createSignal, type Setter } from "solid-js";
import type {
  Resolution,
  RunOutcome,
  TokenUsage,
  Author,
  EventEnvelope,
  ItemKind,
  ItemMeta,
  ItemSnapshot,
  ItemStatus,
  OpenRequest,
  PresencePeer,
  QueueEntry,
  RpcOk,
  ServerMsg,
  ThreadSnapshot,
  ThreadSummary,
} from "../gen/proto";
import { idUnixMs } from "../lib/ids";
import { sliceFromByte, truncateToBytes, utf8Length } from "../lib/utf8";

type Delta = Extract<ServerMsg, { type: "delta" }>;
type ItemText = Extract<RpcOk, { type: "item_text" }>;

/** Work the environment must do on the thread's behalf after applying a message. */
export type ThreadEffect =
  /** Repair an offset gap: `item.text(item_id, from)`. */
  | { type: "fetch_text"; item_id: string; from: number }
  /** The seq stream has a hole (or the daemon said RESYNC): subscribe again from here. */
  | { type: "resubscribe"; from_seq: number };

export type SubscriptionState = "idle" | "subscribing" | "live" | "resyncing";

/** A request that was answered, withdrawn or cut off, kept briefly so everyone sees who won. */
export interface ResolvedRequest {
  request: OpenRequest;
  resolution: Resolution;
  atMs: number;
}

/** Item kinds whose finished output snapshots may leave out (see `loadDeferred`). */
export const DEFERRED_KINDS: ReadonlySet<ItemKind> = new Set(["tool_call", "command", "file_change", "mcp_tool_call", "web_search"]);

/** Items an on-device copy keeps (a daemon snapshot carries about 60). */
const CACHED_ITEMS = 80;
/** Tool output longer than this is left out of the copy and fetched when drawn. */
const CACHED_OUTPUT_BYTES = 2_048;

/** How many resolved requests a thread remembers for display. */
export const MAX_RESOLVED = 20;

/** Deltas waiting for their `item.started` (deltas are published before commit, events after). */
const MAX_EARLY_ITEMS = 64;
/** Out-of-order deltas kept per item while its gap is fetched. */
const MAX_STASHED = 256;

/**
 * One transcript item. Text, status and metadata are separate signals so a streamed token
 * re-renders exactly one text node and nothing else in the list (R4 §8.6).
 */
export class ItemModel {
  readonly id: string;
  ordinal: number;
  kind: ItemKind;
  runId: string | null;
  author: Author | null;
  readonly text: Accessor<string>;
  readonly status: Accessor<ItemStatus>;
  readonly meta: Accessor<ItemMeta>;
  /** True while bytes past the daemon-confirmed length are shown (never cached). */
  readonly provisional: Accessor<boolean>;
  readonly #setText: Setter<string>;
  readonly #setStatus: Setter<ItemStatus>;
  readonly #setMeta: Setter<ItemMeta>;
  readonly #setProvisional: Setter<boolean>;
  #value: string;
  /** UTF-8 length of the text, the unit of delta offsets. */
  bytes: number;
  /** Bytes the daemon has confirmed (snapshot, `item.text` reply, completion). */
  committed: number;
  /** Full byte length the daemon last named; `bytes` is short of it until a fetch fills it. */
  fullBytes: number;
  /** A gap fetch is in flight. */
  fetching = false;
  /**
   * Tool output the snapshot left out (the daemon sends it empty to keep thread opens small);
   * fetched once the row is drawn (`ThreadModel.loadDeferred`).
   */
  deferred = false;
  readonly stashed = new Map<number, string>();

  constructor(init: {
    id: string;
    ordinal: number;
    kind: ItemKind;
    runId?: string | null;
    author?: Author | null;
    status: ItemStatus;
    meta?: ItemMeta;
    text?: string;
    textLen?: number;
  }) {
    this.id = init.id;
    this.ordinal = init.ordinal;
    this.kind = init.kind;
    this.runId = init.runId ?? null;
    this.author = init.author ?? null;
    this.#value = init.text ?? "";
    this.bytes = utf8Length(this.#value);
    this.committed = this.bytes;
    this.fullBytes = init.textLen ?? this.bytes;
    [this.text, this.#setText] = createSignal(this.#value);
    [this.status, this.#setStatus] = createSignal(init.status);
    [this.meta, this.#setMeta] = createSignal<ItemMeta>(init.meta ?? {});
    [this.provisional, this.#setProvisional] = createSignal(false);
  }

  /** The text without subscribing (for reducers). */
  get value(): string {
    return this.#value;
  }

  setStatus(s: ItemStatus): void {
    this.#setStatus(s);
  }

  setMeta(m: ItemMeta): void {
    this.#setMeta(m);
  }

  append(text: string, confirmed: boolean): void {
    if (text.length === 0) return;
    this.#value += text;
    this.bytes += utf8Length(text);
    if (confirmed) this.committed = this.bytes;
    this.#setText(this.#value);
    this.#syncProvisional();
  }

  /** Cuts the text back to `len` bytes (a reconnect drops the unconfirmed tail). */
  truncate(len: number): void {
    if (len >= this.bytes) return;
    this.#value = truncateToBytes(this.#value, len);
    this.bytes = utf8Length(this.#value);
    this.committed = Math.min(this.committed, this.bytes);
    this.#setText(this.#value);
    this.#syncProvisional();
  }

  confirm(len: number): void {
    this.committed = Math.max(this.committed, Math.min(len, this.bytes));
    this.#syncProvisional();
  }

  #syncProvisional(): void {
    this.#setProvisional(this.bytes > this.committed);
  }
}

function itemFromSnapshot(s: ItemSnapshot): ItemModel {
  return new ItemModel({
    id: s.item_id,
    ordinal: s.ordinal,
    kind: s.kind,
    runId: s.run_id ?? null,
    author: s.author ?? null,
    status: s.status,
    meta: s.meta,
    text: s.text,
    textLen: s.text_len,
  });
}

/**
 * Client state of one thread: the item window, open requests, queue and the stream cursor.
 * Reducers are synchronous and return effects instead of calling the network, so the protocol
 * rules (seq dedup and gaps, delta offsets, provisional tails, RESYNC) are unit-testable.
 */
export class ThreadModel {
  readonly id: string;
  /** Last durable seq applied. 0 until a snapshot or the first event. */
  headSeq = 0;
  /** A snapshot or replay established the cursor; only then may it be resumed. */
  hasCursor = false;
  /** Counts applied snapshots, so a `thread.history` reply can tell its window was replaced. */
  snapshotGen = 0;
  readonly items = new Map<string, ItemModel>();
  readonly order: Accessor<string[]>;
  readonly summary: Accessor<ThreadSummary | null>;
  readonly requests: Accessor<OpenRequest[]>;
  readonly queue: Accessor<QueueEntry[]>;
  readonly activeRun: Accessor<string | null>;
  readonly hasMoreBefore: Accessor<boolean>;
  readonly presence: Accessor<PresencePeer[]>;
  /** Bumps on every membership or sharing event (M5 share feature refetches on it). */
  readonly shareEpoch: Accessor<number>;
  readonly #setShareEpoch: Setter<number>;
  /** PTY viewing for members, from `thread.pty_view` (`null` until an event or a fetch says). */
  readonly ptyView: Accessor<boolean | null>;
  readonly #setPtyView: Setter<boolean | null>;
  readonly subscription: Accessor<SubscriptionState>;
  /** Bumps when the thread's files changed in git terms (a checkpoint captured, a revert). */
  readonly gitEpoch: Accessor<number>;
  readonly #setGitEpoch: Setter<number>;
  readonly setSubscription: Setter<SubscriptionState>;
  /** Latest token usage (context % indicator). */
  readonly usage: Accessor<TokenUsage | null>;
  readonly resolved: Accessor<ResolvedRequest[]>;
  /** How the most recent run ended (shown until the next one starts). */
  readonly lastOutcome: Accessor<RunOutcome | null>;
  /** Wall-clock start of the active run, for the elapsed timer. */
  readonly runStartedMs: Accessor<number | null>;
  readonly #setUsage: Setter<TokenUsage | null>;
  readonly #setResolved: Setter<ResolvedRequest[]>;
  readonly #setLastOutcome: Setter<RunOutcome | null>;
  readonly #setRunStartedMs: Setter<number | null>;
  readonly #setOrder: Setter<string[]>;
  readonly #setSummary: Setter<ThreadSummary | null>;
  readonly #setRequests: Setter<OpenRequest[]>;
  readonly #setQueue: Setter<QueueEntry[]>;
  readonly #setActiveRun: Setter<string | null>;
  readonly #setHasMoreBefore: Setter<boolean>;
  readonly #setPresence: Setter<PresencePeer[]>;
  readonly #early = new Map<string, Delta[]>();

  constructor(id: string, summary: ThreadSummary | null = null) {
    this.id = id;
    [this.order, this.#setOrder] = createSignal<string[]>([]);
    [this.summary, this.#setSummary] = createSignal(summary);
    [this.requests, this.#setRequests] = createSignal<OpenRequest[]>([]);
    [this.queue, this.#setQueue] = createSignal<QueueEntry[]>([]);
    [this.activeRun, this.#setActiveRun] = createSignal<string | null>(null);
    [this.hasMoreBefore, this.#setHasMoreBefore] = createSignal(false);
    [this.presence, this.#setPresence] = createSignal<PresencePeer[]>([]);
    [this.shareEpoch, this.#setShareEpoch] = createSignal(0);
    [this.ptyView, this.#setPtyView] = createSignal<boolean | null>(null);
    [this.subscription, this.setSubscription] = createSignal<SubscriptionState>("idle");
    [this.gitEpoch, this.#setGitEpoch] = createSignal(0);
    [this.usage, this.#setUsage] = createSignal<TokenUsage | null>(null);
    [this.resolved, this.#setResolved] = createSignal<ResolvedRequest[]>([]);
    [this.lastOutcome, this.#setLastOutcome] = createSignal<RunOutcome | null>(null);
    [this.runStartedMs, this.#setRunStartedMs] = createSignal<number | null>(null);
  }

  /**
   * The thread as last confirmed by the daemon, for the on-device copy (`transcript-cache.ts`):
   * the newest {@link CACHED_ITEMS} items at `headSeq`, `null` before the first snapshot. Text
   * still being fetched keeps its full length, so applying the copy asks for the rest again.
   */
  toSnapshot(): ThreadSnapshot | null {
    const thread = this.summary();
    if (!this.hasCursor || !thread) return null;
    const order = this.order();
    const items: ItemSnapshot[] = [];
    for (const id of order.slice(-CACHED_ITEMS)) {
      const item = this.items.get(id)!;
      const live = item.status() === "in_progress";
      const tool = DEFERRED_KINDS.has(item.kind);
      // Finished tool output is fetched when its row is drawn, as in the daemon's snapshots.
      const leaveOut = tool && !live && (item.bytes < item.fullBytes || item.bytes > CACHED_OUTPUT_BYTES);
      const text = leaveOut ? "" : item.committed < item.bytes ? truncateToBytes(item.value, item.committed) : item.value;
      items.push({
        item_id: item.id,
        ordinal: item.ordinal,
        kind: item.kind,
        run_id: item.runId,
        author: item.author,
        status: item.status(),
        meta: item.meta(),
        text,
        text_len: live ? utf8Length(text) : Math.max(item.fullBytes, item.bytes),
      });
    }
    return {
      thread: { ...thread, head_seq: this.headSeq },
      head_seq: this.headSeq,
      items,
      open_requests: this.requests(),
      queue: this.queue(),
      active_run: this.activeRun(),
      has_more_before: this.hasMoreBefore() || order.length > CACHED_ITEMS,
      usage: this.usage(),
      last_outcome: this.lastOutcome(),
    };
  }

  /** Text of the user's earlier prompts, newest first (composer prompt recall). */
  userPrompts(): string[] {
    const out: string[] = [];
    const order = this.order();
    for (let i = order.length - 1; i >= 0 && out.length < 100; i--) {
      const item = this.items.get(order[i]!);
      if (item?.kind === "user_message" && item.value.trim()) out.push(item.value);
    }
    return out;
  }

  item(id: string): ItemModel | undefined {
    return this.items.get(id);
  }

  setSummary(s: ThreadSummary): void {
    this.#setSummary(s);
  }

  setPresence(peers: PresencePeer[]): void {
    this.#setPresence(peers);
  }

  /** Replaces everything: a snapshot is the daemon's whole truth at `head_seq`. */
  applySnapshot(snap: ThreadSnapshot): ThreadEffect[] {
    this.snapshotGen++;
    this.items.clear();
    const order: string[] = [];
    for (const s of snap.items) {
      this.items.set(s.item_id, itemFromSnapshot(s));
      order.push(s.item_id);
    }
    this.headSeq = snap.head_seq;
    this.hasCursor = true;
    this.#setOrder(order);
    this.#setSummary(snap.thread);
    this.#setRequests(snap.open_requests);
    this.#setQueue(snap.queue);
    const sameRun = !!snap.active_run && snap.active_run === this.activeRun();
    this.#setActiveRun(snap.active_run ?? null);
    this.#setHasMoreBefore(snap.has_more_before);
    this.#setUsage(snap.usage ?? null);
    this.#setLastOutcome(snap.active_run ? null : (snap.last_outcome ?? null));
    // Opened mid-turn: the run id is a UUIDv7, stamped when the run started.
    if (!sameRun) this.#setRunStartedMs(snap.active_run ? idUnixMs(snap.active_run) : null);
    this.setSubscription("live");
    const effects: ThreadEffect[] = [];
    // A large body arrives as a prefix; fetch the rest. Finished tool output is fetched only
    // when its row is drawn (`loadDeferred`): most of it is never looked at.
    for (const s of snap.items) {
      const item = this.items.get(s.item_id)!;
      if (item.bytes >= s.text_len) continue;
      if (DEFERRED_KINDS.has(s.kind) && s.status !== "in_progress") item.deferred = true;
      else this.#requestFetch(item, effects);
    }
    // Deltas that raced ahead of the snapshot may continue it.
    for (const [id, early] of this.#early) {
      const item = this.items.get(id);
      if (!item) continue;
      this.#early.delete(id);
      for (const d of early) this.#applyDeltaTo(item, d, effects);
    }
    return effects;
  }

  /**
   * Older items from `thread.history`, newest last. `from` is the request's view of the thread:
   * the snapshot generation and the oldest ordinal it paged before. A page that no longer joins
   * the oldest held item (a snapshot replaced the window while it was in flight) is dropped, so
   * it cannot leave a silent gap; returns whether it was applied.
   */
  prependHistory(items: ItemSnapshot[], hasMoreBefore: boolean, from?: { gen: number; beforeOrdinal: number }): boolean {
    if (from) {
      const first = this.order()[0];
      const oldest = first !== undefined ? this.items.get(first) : undefined;
      if (from.gen !== this.snapshotGen || oldest?.ordinal !== from.beforeOrdinal) return false;
    }
    const fresh = items.filter((s) => !this.items.has(s.item_id));
    for (const s of fresh) {
      const item = itemFromSnapshot(s);
      // Tool output pages in empty, like in snapshots; the row fetches it when drawn.
      if (DEFERRED_KINDS.has(s.kind) && s.status !== "in_progress" && item.bytes < s.text_len) item.deferred = true;
      this.items.set(s.item_id, item);
    }
    this.#setOrder((o) => [...fresh.map((s) => s.item_id), ...o]);
    this.#setHasMoreBefore(hasMoreBefore);
    return true;
  }

  applyEvent(env: EventEnvelope): ThreadEffect[] {
    if (env.seq <= this.headSeq) return []; // replayed duplicate
    if (this.hasCursor && env.seq !== this.headSeq + 1) {
      this.setSubscription("resyncing");
      return [{ type: "resubscribe", from_seq: this.headSeq }];
    }
    this.headSeq = env.seq;
    this.hasCursor = true;
    const effects: ThreadEffect[] = [];
    const ev = env.event;
    const patch = (p: Partial<ThreadSummary>) => {
      const s = this.summary();
      if (s) this.#setSummary({ ...s, ...p, head_seq: env.seq, updated_ms: env.at_ms });
    };
    switch (ev.type) {
      case "thread.created":
        patch({ title: ev.title, selection: ev.selection });
        break;
      case "thread.renamed":
        patch({ title: ev.title });
        break;
      case "thread.pinned":
        patch({ pinned_ms: ev.pinned ? env.at_ms : null });
        break;
      case "thread.archived":
        patch({ archived_ms: ev.archived ? env.at_ms : null });
        break;
      case "thread.tainted":
        patch({ tainted: ev.tainted, taint_cap: ev.tainted ? (ev.cap ?? null) : null });
        break;
      case "thread.pty_view":
        this.#setPtyView(ev.allowed);
        this.#setShareEpoch((n) => n + 1);
        break;
      case "thread.worktree":
        patch({ worktree: ev.worktree });
        break;
      case "selection.changed":
        patch({ selection: ev.selection });
        break;
      case "message.user":
        this.#upsertItem({
          id: ev.item_id,
          kind: "user_message",
          status: "completed",
          author: env.author ?? null,
          text: ev.input.text,
        });
        break;
      case "comment.added":
        this.#upsertItem({
          id: ev.item_id,
          kind: "comment",
          status: "completed",
          author: env.author ?? null,
          text: ev.text,
        });
        break;
      case "thread.notice":
        break;
      case "queue.changed":
        this.#setQueue(ev.queue);
        break;
      case "run.started":
        // `message.user` carries no run; the prompt that starts one is named here (a revert
        // to it needs to know it started a turn).
        if (ev.item_id) {
          const prompt = this.items.get(ev.item_id);
          if (prompt) prompt.runId = ev.run_id;
        }
        this.#setActiveRun(ev.run_id);
        this.#setRunStartedMs(env.at_ms);
        this.#setLastOutcome(null);
        patch({ status: "running" });
        break;
      case "run.completed":
        if (this.activeRun() === ev.run_id) {
          this.#setActiveRun(null);
          this.#setRunStartedMs(null);
        }
        this.#setLastOutcome(ev.outcome);
        if (ev.usage) this.#setUsage(ev.usage);
        patch({ status: ev.outcome.type === "failed" ? "error" : ev.outcome.type === "interrupted" ? "interrupted" : "idle" });
        break;
      case "item.started": {
        const item = this.#upsertItem({
          id: ev.item_id,
          kind: ev.kind,
          status: "in_progress",
          ordinal: ev.ordinal,
          runId: ev.run_id ?? null,
          meta: ev.meta,
          author: env.author ?? null,
        });
        const early = this.#early.get(ev.item_id);
        if (early) {
          this.#early.delete(ev.item_id);
          for (const d of early) this.#applyDeltaTo(item, d, effects);
        }
        break;
      }
      case "item.updated":
        this.items.get(ev.item_id)?.setMeta(ev.meta);
        break;
      case "item.completed": {
        const item = this.items.get(ev.item_id);
        if (!item) break;
        item.setStatus(ev.status);
        item.fullBytes = ev.text_len;
        if (item.bytes > ev.text_len) item.truncate(ev.text_len);
        if (item.bytes < ev.text_len) this.#requestFetch(item, effects);
        else item.confirm(ev.text_len);
        break;
      }
      case "request.opened":
        this.#setRequests((rs) => [...rs.filter((r) => r.request_id !== ev.request.request_id), ev.request]);
        break;
      case "request.resolved": {
        const req = this.requests().find((r) => r.request_id === ev.request_id);
        if (req) {
          this.#setResolved((list) => [...list.slice(-(MAX_RESOLVED - 1)), { request: req, resolution: ev.resolution, atMs: env.at_ms }]);
        }
        this.#setRequests((rs) => rs.filter((r) => r.request_id !== ev.request_id));
        break;
      }
      case "checkpoint.captured":
      case "git.reverted":
        this.#setGitEpoch((n) => n + 1);
        break;
      case "thread.rewound":
        this.#dropFrom(ev.item_id, ev.ordinal);
        // The run whose outcome was shown is gone, and a git thread's later checkpoints too.
        this.#setLastOutcome(null);
        this.#setGitEpoch((n) => n + 1);
        break;
      case "member.joined":
      case "member.role_changed":
      case "member.left":
      case "member.cap_changed":
        // The share feature refetches `member.list` when this moves.
        this.#setShareEpoch((n) => n + 1);
        break;
      case "thread.deleted":
        break;
    }
    return effects;
  }

  applyDelta(d: Delta): ThreadEffect[] {
    const item = this.items.get(d.item_id);
    if (!item) {
      if (!this.#early.has(d.item_id) && this.#early.size >= MAX_EARLY_ITEMS) {
        this.#early.delete(this.#early.keys().next().value!);
      }
      const list = this.#early.get(d.item_id) ?? [];
      list.push(d);
      this.#early.set(d.item_id, list);
      return [];
    }
    const effects: ThreadEffect[] = [];
    this.#applyDeltaTo(item, d, effects);
    return effects;
  }

  /** An `item.text` reply: daemon-confirmed bytes from `from`. */
  applyItemText(r: ItemText): ThreadEffect[] {
    const item = this.items.get(r.item_id);
    if (!item) return [];
    item.fetching = false;
    const effects: ThreadEffect[] = [];
    if (r.from > item.bytes) {
      // Our text shrank since asking (reconnect truncation); ask again from where we are.
      this.#requestFetch(item, effects);
      return effects;
    }
    this.#splice(item, r.from, r.text, true);
    item.confirm(r.from + utf8Length(r.text));
    if (r.complete && item.bytes > r.text_len) item.truncate(r.text_len);
    this.#drainStash(item);
    return effects;
  }

  /**
   * Before re-subscribing after a reconnect or RESYNC: drop every unconfirmed tail (the daemon
   * may have lost it in a crash, and the deltas in between are gone) and fetch from the
   * confirmed length.
   */
  dropProvisional(): ThreadEffect[] {
    const effects: ThreadEffect[] = [];
    this.#early.clear();
    for (const item of this.items.values()) {
      item.stashed.clear();
      item.fetching = false;
      if (item.status() !== "in_progress") continue;
      item.truncate(item.committed);
      this.#requestFetch(item, effects);
    }
    return effects;
  }

  /** RESYNC from the hub: our backlog was dropped. */
  resync(fromSeq: number): ThreadEffect[] {
    this.setSubscription("resyncing");
    return [...this.dropProvisional(), { type: "resubscribe", from_seq: Math.min(fromSeq, this.headSeq) }];
  }

  #applyDeltaTo(item: ItemModel, d: Delta, effects: ThreadEffect[]): void {
    if (d.offset > item.bytes) {
      if (item.stashed.size < MAX_STASHED) item.stashed.set(d.offset, d.text);
      this.#requestFetch(item, effects);
      return;
    }
    this.#splice(item, d.offset, d.text, false);
    this.#drainStash(item);
  }

  /** Appends whatever part of `text` (starting at byte `offset`) extends the item. */
  #splice(item: ItemModel, offset: number, text: string, confirmed: boolean): void {
    if (offset === item.bytes) return item.append(text, confirmed);
    const end = offset + utf8Length(text);
    if (end <= item.bytes) return; // already have it
    item.append(sliceFromByte(text, item.bytes - offset), confirmed);
  }

  #drainStash(item: ItemModel): void {
    while (item.stashed.size > 0) {
      let progressed = false;
      for (const [offset, text] of item.stashed) {
        if (offset > item.bytes) continue;
        item.stashed.delete(offset);
        this.#splice(item, offset, text, false);
        progressed = true;
      }
      if (!progressed) break;
    }
  }

  /** Fetches output the snapshot deferred, once (the row showing it was drawn). */
  loadDeferred(itemId: string): ThreadEffect[] {
    const item = this.items.get(itemId);
    if (!item?.deferred) return [];
    item.deferred = false;
    const effects: ThreadEffect[] = [];
    this.#requestFetch(item, effects);
    return effects;
  }

  #requestFetch(item: ItemModel, effects: ThreadEffect[]): void {
    if (item.fetching) return;
    item.fetching = true;
    effects.push({ type: "fetch_text", item_id: item.id, from: item.bytes });
  }

  #upsertItem(init: {
    id: string;
    kind: ItemKind;
    status: ItemStatus;
    ordinal?: number;
    runId?: string | null;
    meta?: ItemMeta;
    author?: Author | null;
    text?: string;
  }): ItemModel {
    const existing = this.items.get(init.id);
    if (existing) {
      existing.kind = init.kind;
      if (init.ordinal !== undefined && init.ordinal !== existing.ordinal) {
        existing.ordinal = init.ordinal;
        this.#setOrder((o) => this.#sorted(o));
      }
      if (init.runId !== undefined) existing.runId = init.runId;
      if (init.author) existing.author = init.author;
      if (init.meta) existing.setMeta(init.meta);
      return existing;
    }
    const order = this.order();
    const last = order.length > 0 ? this.items.get(order[order.length - 1]!) : undefined;
    const ordinal = init.ordinal ?? (last ? last.ordinal + 1 : 0);
    const item = new ItemModel({ ...init, ordinal });
    this.items.set(init.id, item);
    // Items almost always arrive in ordinal order; only sort when one does not.
    if (!last || last.ordinal <= ordinal) this.#setOrder([...order, init.id]);
    else this.#setOrder(this.#sorted([...order, init.id]));
    return item;
  }

  /** Removes `itemId` and every item after it (a rewind); by ordinal when it is not held. */
  #dropFrom(itemId: string, ordinal: number): void {
    const order = this.order();
    let at = order.indexOf(itemId);
    if (at < 0) at = order.findIndex((id) => this.items.get(id)!.ordinal >= ordinal);
    if (at < 0) return;
    for (const id of order.slice(at)) {
      this.items.delete(id);
      this.#early.delete(id);
    }
    this.#setOrder(order.slice(0, at));
  }

  #sorted(order: string[]): string[] {
    return [...order].sort((a, b) => this.items.get(a)!.ordinal - this.items.get(b)!.ordinal);
  }
}
