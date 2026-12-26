import type { ThreadSnapshot } from "../gen/proto";

/**
 * Recently opened conversations, kept on this device so a fresh launch draws them at once and
 * then asks the daemon only for what happened since (`subscribe` / hello `resume` from the saved
 * `head_seq`). A saved copy is exactly what a client that lost its connection at that seq holds,
 * so catching up is the ordinary resume path; the daemon answers with a whole snapshot when the
 * copy is too old to replay.
 *
 * Stored in IndexedDB (the browser's or webview's own storage, like the thread list). Removing
 * a machine, losing access to it, or deleting a thread removes its copies. Everything here is a
 * convenience: any failure means the thread loads from the daemon as if nothing was saved.
 */
export interface TranscriptCache {
  load(threadId: string): Promise<ThreadSnapshot | null>;
  save(snaps: ThreadSnapshot[]): Promise<void>;
  /** Forgets one thread. */
  remove(threadId: string): Promise<void>;
  /** Forgets every thread of this environment `keep` does not name. */
  retain(keep: ReadonlySet<string>): Promise<void>;
  clear(): Promise<void>;
}

/** Bump when a saved copy could no longer be read by the current code. */
const VERSION = 1;
const STORE = "threads";
/** Conversations kept across all machines; the longest unsaved go first. */
export const MAX_CACHED_THREADS = 60;
/** Some webviews leave an IndexedDB request hanging after a resume; never wait on one longer. */
const LOAD_TIMEOUT_MS = 400;

interface Entry {
  v: number;
  saved_ms: number;
  snap: ThreadSnapshot;
}

let shared: Promise<IDBDatabase> | null = null;

function open(factory: IDBFactory): Promise<IDBDatabase> {
  return new Promise((resolve, reject) => {
    const req = factory.open("tandem-transcripts", 1);
    req.onupgradeneeded = () => req.result.createObjectStore(STORE).createIndex("saved", "saved_ms");
    req.onsuccess = () => {
      // Another tab upgrading or a closed store: reopen on next use.
      req.result.onclose = () => (shared = null);
      req.result.onversionchange = () => {
        req.result.close();
        shared = null;
      };
      resolve(req.result);
    };
    req.onerror = () => reject(req.error ?? new Error("IndexedDB unavailable"));
  });
}

function db(): Promise<IDBDatabase> {
  if (!shared) {
    shared = open(indexedDB);
    shared.catch(() => (shared = null));
  }
  return shared;
}

/** Runs `f` in one transaction; resolves when it is durable. */
async function run(mode: IDBTransactionMode, f: (s: IDBObjectStore) => void): Promise<void> {
  const d = await db();
  await new Promise<void>((resolve, reject) => {
    const tx = d.transaction(STORE, mode);
    tx.oncomplete = () => resolve();
    tx.onerror = tx.onabort = () => reject(tx.error ?? new Error("IndexedDB transaction failed"));
    f(tx.objectStore(STORE));
  });
}

export function transcriptCache(envId: string): TranscriptCache | undefined {
  if (typeof indexedDB === "undefined") return undefined;
  const key = (threadId: string) => `${envId}/${threadId}`;
  // "0" sorts right after "/": every key of this environment and no other.
  const mine = () => IDBKeyRange.bound(`${envId}/`, `${envId}0`, false, true);
  return {
    async load(threadId) {
      let entry: Entry | undefined;
      const read = run("readonly", (s) => {
        const req = s.get(key(threadId));
        req.onsuccess = () => (entry = req.result as Entry | undefined);
      }).then(
        () => (entry?.v === VERSION && entry.snap?.thread?.thread_id === threadId ? entry.snap : null),
        () => null,
      );
      return Promise.race([read, new Promise<null>((r) => setTimeout(() => r(null), LOAD_TIMEOUT_MS))]);
    },
    save: (snaps) =>
      run("readwrite", (s) => {
        const now = Date.now();
        for (const snap of snaps) s.put({ v: VERSION, saved_ms: now, snap } satisfies Entry, key(snap.thread.thread_id));
        const count = s.count();
        count.onsuccess = () => {
          let over = count.result - MAX_CACHED_THREADS;
          if (over <= 0) return;
          const cur = s.index("saved").openKeyCursor();
          cur.onsuccess = () => {
            const c = cur.result;
            if (!c || over-- <= 0) return;
            s.delete(c.primaryKey);
            c.continue();
          };
        };
      }).catch(() => {}),
    remove: (threadId) => run("readwrite", (s) => void s.delete(key(threadId))).catch(() => {}),
    retain: (keep) =>
      run("readwrite", (s) => {
        const keys = s.getAllKeys(mine());
        keys.onsuccess = () => {
          for (const k of keys.result) if (!keep.has(String(k).slice(envId.length + 1))) s.delete(k);
        };
      }).catch(() => {}),
    clear: () => run("readwrite", (s) => void s.delete(mine())).catch(() => {}),
  };
}
