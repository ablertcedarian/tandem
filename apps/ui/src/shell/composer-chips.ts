import { type Accessor, createSignal, type Setter } from "solid-js";

/**
 * Context chips waiting in a thread's composer (SPEC §8: diff line comments become composer
 * chips; R6 §3.15 also lists terminal excerpts and files). Features add chips here without
 * importing the composer; the composer renders them and folds their `context` into the prompt
 * when the user sends.
 */
export interface ComposerChip {
  id: string;
  /** Who made it, e.g. "diff-comment"; lets a feature find its own chips. */
  kind: string;
  /** Short text on the chip. */
  label: string;
  /** Longer text for the tooltip. */
  title?: string;
  /** What the agent receives, prepended to the message. */
  context: string;
  /** Feature-defined anchor (a diff line) so the source can mark what is already attached. */
  anchor?: string;
}

const lists = new Map<string, [Accessor<ComposerChip[]>, Setter<ComposerChip[]>]>();
let nextId = 0;

/**
 * Chips are a draft of the next message, so they survive a reload: each thread's list is kept
 * in device storage (`tandem.chips.<env>/<thread>`) and dropped when it empties (sent).
 */
type ChipStorage = Pick<Storage, "getItem" | "setItem" | "removeItem">;
let storage: ChipStorage | null = (() => {
  try {
    return typeof localStorage === "undefined" ? null : localStorage;
  } catch {
    return null;
  }
})();

/** Swaps the device storage (tests); also forgets lists loaded so far. */
export function setChipStorage(s: ChipStorage | null): void {
  storage = s;
  lists.clear();
}

const storageKey = (key: string) => `tandem.chips.${key}`;

function load(key: string): ComposerChip[] {
  try {
    const parsed: unknown = JSON.parse(storage?.getItem(storageKey(key)) ?? "[]");
    if (!Array.isArray(parsed)) return [];
    return parsed
      .filter((c): c is ComposerChip => !!c && typeof c.kind === "string" && typeof c.label === "string" && typeof c.context === "string")
      .map((c) => ({ ...c, id: `chip-${++nextId}` }));
  } catch {
    return [];
  }
}

function save(key: string, chips: readonly ComposerChip[]): void {
  try {
    if (chips.length === 0) storage?.removeItem(storageKey(key));
    else storage?.setItem(storageKey(key), JSON.stringify(chips.map(({ id: _id, ...rest }) => rest)));
  } catch {
    // Full or blocked storage: the chips still work for this page's life.
  }
}

function list(envId: string, threadId: string): [Accessor<ComposerChip[]>, Setter<ComposerChip[]>] {
  const key = `${envId}/${threadId}`;
  let l = lists.get(key);
  if (!l) {
    const [get, set] = createSignal<ComposerChip[]>(load(key));
    const persist = ((v: ComposerChip[] | ((prev: ComposerChip[]) => ComposerChip[])) => {
      const next = set(v as never) as ComposerChip[];
      save(key, next);
      return next;
    }) as Setter<ComposerChip[]>;
    lists.set(key, (l = [get, persist]));
  }
  return l;
}

export function composerChips(envId: string, threadId: string): ComposerChip[] {
  return list(envId, threadId)[0]();
}

export function addComposerChip(envId: string, threadId: string, chip: Omit<ComposerChip, "id">): string {
  const id = `chip-${++nextId}`;
  list(envId, threadId)[1]((cs) => [...cs, { ...chip, id }]);
  return id;
}

export function removeComposerChip(envId: string, threadId: string, id: string): void {
  list(envId, threadId)[1]((cs) => cs.filter((c) => c.id !== id));
}

export function clearComposerChips(envId: string, threadId: string): void {
  list(envId, threadId)[1]([]);
}

/** The prompt the agent receives: each chip's context, then the typed message. */
export function promptWithChips(chips: readonly ComposerChip[], text: string): string {
  const parts = chips.map((c) => c.context.trim()).filter(Boolean);
  if (text.trim()) parts.push(text.trim());
  return parts.join("\n\n");
}

/**
 * Text waiting to be put into a thread's composer (a fork offers the prompt it was cut before).
 * The composer takes it once, when it shows that thread; nothing is persisted.
 */
const [seeds, setSeeds] = createSignal<ReadonlyMap<string, string>>(new Map());

export function seedComposer(envId: string, threadId: string, text: string): void {
  setSeeds((m) => new Map(m).set(`${envId}/${threadId}`, text));
}

/** The seed for the thread, if any, removing it. Reactive: a composer can watch it. */
export function takeComposerSeed(envId: string, threadId: string): string | undefined {
  const key = `${envId}/${threadId}`;
  const text = seeds().get(key);
  if (text !== undefined) {
    queueMicrotask(() =>
      setSeeds((m) => {
        const next = new Map(m);
        next.delete(key);
        return next;
      }),
    );
  }
  return text;
}

/**
 * The typed text of each thread's composer, so switching threads (which remounts the composer)
 * or reloading keeps it: in device storage (`tandem.draft.<env>/<thread>`), dropped when empty.
 */
const draftKey = (envId: string, threadId: string) => `tandem.draft.${envId}/${threadId}`;

export function composerDraft(envId: string, threadId: string): string {
  try {
    return storage?.getItem(draftKey(envId, threadId)) ?? "";
  } catch {
    return "";
  }
}

export function setComposerDraft(envId: string, threadId: string, text: string): void {
  try {
    if (text.trim()) storage?.setItem(draftKey(envId, threadId), text);
    else storage?.removeItem(draftKey(envId, threadId));
  } catch {
    // Full or blocked storage: the draft lives as long as the composer.
  }
}
