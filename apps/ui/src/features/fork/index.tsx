import { A } from "@solidjs/router";
import { type Accessor, batch, createEffect, createMemo, createSignal, For, on, onCleanup, type Setter, Show } from "solid-js";
import { copyText } from "../../lib/copy";
import { threadPath } from "../../shell/context";
import { openAside, registerPanel, requestedAside, type ThreadContext } from "../../shell/extensions";
import type { Environment } from "../../state/environment";
import { Button, Icon, openContextMenu, toast, useShortcut, wantsNativeContextMenu } from "../../ui";
import { formatElapsed } from "../activity/model";
import { Markdown } from "../transcript/Markdown";
import { asideLimit, asideText, chatTitle, type Exchange, threadMessage } from "./model";

/**
 * Forks and side questions (SPEC M6): the "Forked from …" link in a fork's header, and the
 * side chat ("btw"), a right-hand panel that asks quick questions with the thread's context on
 * a throwaway fork of its session (`thread.aside`) without interrupting or appearing in the
 * thread. A thread can have several side chats, each a tab. An answer can be dismissed or sent to the thread as a message. "Fork from here"
 * itself lives on transcript messages.
 */

export const SIDE_CHAT_PANEL = "side-chat";

/** One side chat: a line of questions with its own history and unsent text. */
interface Chat {
  /** Its number in the thread, from 1; numbers are not reused. */
  n: number;
  list: Accessor<Exchange[]>;
  setList: Setter<Exchange[]>;
  draft: Accessor<string>;
  setDraft: Setter<string>;
}

/** A thread's side chats. There is always at least one. */
interface Chats {
  all: Accessor<Chat[]>;
  active: Accessor<Chat>;
  select: (c: Chat) => void;
  add: () => void;
  close: (c: Chat) => void;
}

/** Side chats outlive the panel being closed: one set per environment/thread for the page's life. */
const threads = new Map<string, Chats>();
let nextExchange = 0;
/** The last `openAside` request a side chat acted on, so a remount does not ask it again. */
let handledRequest = 0;

/** The thread's own composer (not the side chat's) has the caret. */
function mainComposerFocused(): boolean {
  const a = document.activeElement;
  return a instanceof HTMLTextAreaElement && !a.closest(".side-chat");
}

/** Puts the caret in the thread's own composer, leaving its Preview tab if that is showing. */
function focusMainComposer(): void {
  const composer = document.querySelector<HTMLElement>(".composer");
  const area = composer?.querySelector<HTMLTextAreaElement>("textarea");
  if (!area) return;
  if (area.hidden) composer?.querySelector<HTMLButtonElement>('.composer-tabs [role="tab"]')?.click();
  area.focus({ preventScroll: true });
}

/** Mod+Shift+B: to the side chat (opening it if needed), or back to the thread when already in it. */
function switchChat(): void {
  if (document.activeElement?.closest(".side-chat")) focusMainComposer();
  else openAside(SIDE_CHAT_PANEL);
}

function newChat(n: number): Chat {
  const [list, setList] = createSignal<Exchange[]>([]);
  const [draft, setDraft] = createSignal("");
  return { n, list, setList, draft, setDraft };
}

function chatsOf(envId: string, threadId: string): Chats {
  const key = `${envId}/${threadId}`;
  const known = threads.get(key);
  if (known) return known;
  let last = 1;
  const first = newChat(last);
  const [all, setAll] = createSignal([first]);
  const [active, setActive] = createSignal(first);
  const select = (c: Chat) => setActive(() => c);
  const chats: Chats = {
    all,
    active,
    select,
    add: () => {
      const c = newChat(++last);
      batch(() => {
        setAll((l) => [...l, c]);
        select(c);
      });
    },
    close: (c) =>
      batch(() => {
        const at = all().indexOf(c);
        const rest = all().filter((x) => x !== c);
        if (at < 0 || rest.length === 0) return;
        if (active() === c) select(rest[Math.min(at, rest.length - 1)]!);
        setAll(rest);
      }),
  };
  threads.set(key, chats);
  return chats;
}

async function askAside(env: Environment, threadId: string, chat: Chat, question: string): Promise<void> {
  const q = question.trim();
  if (!q) return;
  const id = ++nextExchange;
  const earlier = chat.list();
  chat.setList((l) => [...l, { id, question: q, askedMs: Date.now() }]);
  const settle = (patch: Partial<Exchange>) => chat.setList((l) => l.map((e) => (e.id === id ? { ...e, ...patch } : e)));
  const ask = (text: string) => env.call({ type: "thread.aside", thread_id: threadId, text });
  try {
    const ok = await ask(asideText(earlier, q)).catch((e: Error) => {
      // An older daemon takes less: ask again with only as much of the side chat as it accepts.
      const max = asideLimit(e.message);
      const shorter = max === null ? null : asideText(earlier, q, max);
      if (max === null || shorter === null || new TextEncoder().encode(shorter).length > max) throw e;
      return ask(shorter);
    });
    if (ok.type === "aside") settle({ answer: ok.text, native: ok.native });
    else settle({ error: `The machine sent an unexpected reply (${ok.type}); it may run a different tandem version` });
  } catch (e) {
    settle({ error: (e as Error).message });
  }
}

/** A fork's header: where it came from. Also owns the side chat shortcut (Mod+Shift+B). */
function ForkOrigin(props: Partial<ThreadContext>) {
  const env = props.env!;
  const threadId = props.threadId!;
  const parent = () => env.thread(threadId).summary()?.parent_thread_id ?? null;
  useShortcut({ key: "b", mod: true, shift: true }, switchChat);
  return (
    <Show when={parent()}>
      {(p) => (
        <A class="fork-origin muted small" href={threadPath(env.id, p())} title="Open the thread this one was forked from" data-testid="fork-origin">
          <Icon name="branch" size={12} /> Forked from <bdi>{env.thread(p()).summary()?.title ?? "another thread"}</bdi>
        </A>
      )}
    </Show>
  );
}

function ExchangeView(props: { env: Environment; threadId: string; exchange: Exchange; onDismiss: () => void; onSent: () => void }) {
  const e = () => props.exchange;
  const [sending, setSending] = createSignal(false);
  const [now, setNow] = createSignal(Date.now());
  const timer = setInterval(() => setNow(Date.now()), 1000);
  onCleanup(() => clearInterval(timer));
  const waiting = () => e().answer === undefined && !e().error;
  createEffect(() => {
    if (!waiting()) clearInterval(timer);
  });
  const send = async () => {
    setSending(true);
    try {
      const ok = await props.env.call({ type: "turn.send", thread_id: props.threadId, input: { text: threadMessage(e()) } });
      toast(ok.type === "turn_accepted" && ok.queued ? "Queued in the thread behind the running turn." : "Sent to the thread.", "info", 2000);
      props.onSent();
    } catch (err) {
      toast(`Could not send to the thread: ${(err as Error).message}`, "warning");
    } finally {
      setSending(false);
    }
  };
  const menu = (ev: MouseEvent) => {
    if (wantsNativeContextMenu(ev.target)) return;
    const answer = e().answer;
    openContextMenu(ev, [
      { label: "Copy question", onSelect: () => void copyText(e().question) },
      ...(answer === undefined ? [] : [{ label: "Copy answer", onSelect: () => void copyText(answer) }]),
    ]);
  };
  return (
    <li class="aside-exchange" data-testid="aside-exchange" onContextMenu={menu}>
      <div class="aside-question">{e().question}</div>
      <div class="aside-actions is-question">
        <button type="button" class="link-button small" onClick={() => void copyText(e().question)} title="Copy your question" data-testid="aside-copy-question">
          <Icon name="copy" size={11} /> Copy
        </button>
      </div>
      <Show
        when={!waiting()}
        fallback={
          <p class="aside-pending">
            <span class="activity-glyph" aria-hidden="true">
              ✻
            </span>
            <span class="activity-verb">Thinking…</span>
            <span class="muted">{formatElapsed(now() - (e().askedMs ?? now()))}</span>
          </p>
        }
      >
        <Show
          when={e().error}
          fallback={
            <div class="aside-answer" title={e().native ? "Answered by a fork of the thread's own session" : "Answered from a summary of the thread"}>
              <Markdown id={`aside-${e().id}`} text={e().answer ?? ""} final />
            </div>
          }
        >
          <p class="field-error">{e().error}</p>
        </Show>
        <div class="aside-actions">
          <Show when={e().answer !== undefined}>
            <button type="button" class="link-button small" onClick={() => void copyText(e().answer ?? "")} title="Copy the answer" data-testid="aside-copy-answer">
              <Icon name="copy" size={11} /> Copy
            </button>
            <button type="button" class="link-button small" disabled={sending() || e().sent} onClick={() => void send()} title="Post this question and answer into the thread" data-testid="aside-send">
              <Icon name={e().sent ? "check" : "arrow-up"} size={11} /> {e().sent ? "Sent to thread" : "Send to thread"}
            </button>
          </Show>
          <button type="button" class="link-button small" onClick={() => props.onDismiss()} data-testid="aside-dismiss">
            <Icon name="close" size={11} /> Remove
          </button>
        </div>
      </Show>
    </li>
  );
}

/** The side chat panel (`thread-aside`): a tab per chat, and the chat showing. */
function SideChat(props: Partial<ThreadContext>) {
  const env = props.env!;
  const threadId = props.threadId!;
  const chats = chatsOf(env.id, threadId);
  let tabs: HTMLDivElement | undefined;
  // Picking or adding a tab puts the caret in it (WebKit does not focus a clicked button).
  const show = (change: () => void) => {
    change();
    queueMicrotask(() => {
      tabs?.querySelector(".aside-tab.is-active")?.scrollIntoView({ block: "nearest", inline: "nearest" });
      tabs?.closest(".side-chat")?.querySelector<HTMLTextAreaElement>(".aside-input")?.focus({ preventScroll: true });
    });
  };
  return (
    <div class="side-chat" data-testid="side-chat">
      <div class="aside-bar">
        <div ref={(el) => (tabs = el)} class="aside-tabs" role="tablist" aria-label="Side chats">
          <For each={chats.all()}>
            {(c) => (
              <span class="aside-tab" classList={{ "is-active": chats.active() === c }}>
                <button type="button" role="tab" aria-selected={chats.active() === c} title={c.list()[0]?.question} onClick={() => show(() => chats.select(c))}>
                  {chatTitle(c.list(), c.n)}
                </button>
                <Show when={chats.all().length > 1}>
                  <button type="button" class="aside-tab-close" aria-label={`Close ${chatTitle(c.list(), c.n)}`} title="Close this side chat" onClick={() => show(() => chats.close(c))}>
                    <Icon name="close" size={10} />
                  </button>
                </Show>
              </span>
            )}
          </For>
        </div>
        <Button size="sm" variant="ghost" aria-label="New side chat" title="New side chat" onClick={() => show(() => chats.add())} data-testid="aside-new">
          <Icon name="plus" size={13} />
        </Button>
        <Button size="sm" variant="ghost" disabled={chats.active().list().length === 0} title="Remove every question and answer in this side chat" onClick={() => chats.active().setList([])} data-testid="aside-clear">
          Clear
        </Button>
      </div>
      <Show when={chats.active()} keyed>
        {(c) => <ChatView env={env} threadId={threadId} chat={c} />}
      </Show>
    </div>
  );
}

function ChatView(props: { env: Environment; threadId: string; chat: Chat }) {
  const { env, threadId, chat } = props;
  const { list, setList, draft, setDraft } = chat;
  let area: HTMLTextAreaElement | undefined;
  let scroller: HTMLUListElement | undefined;
  const ask = () => {
    const q = draft();
    if (!q.trim()) return;
    setDraft("");
    if (area) area.style.height = "";
    void askAside(env, threadId, chat, q);
  };
  const grow = () => {
    if (!area) return;
    area.style.height = "auto";
    area.style.height = `${Math.min(area.scrollHeight, 200)}px`;
  };
  // Unsent text from before the tab was switched away.
  queueMicrotask(grow);
  // By id, so an answer arriving does not redraw the other questions (and drop a text selection).
  const ids = createMemo(() => list().map((e) => e.id), [], { equals: (a, b) => a.length === b.length && a.every((x, i) => x === b[i]) });
  // Keeps the newest exchange in view as questions are asked and answered.
  createEffect(
    on(
      () => list().map((e) => `${e.id}:${e.answer !== undefined || !!e.error}`).join(),
      () => queueMicrotask(() => scroller?.scrollTo({ top: scroller.scrollHeight, behavior: "smooth" })),
    ),
  );
  // Opened with a question (the composer's text): ask it right away.
  createEffect(
    on(requestedAside, (r) => {
      let asked = false;
      if (r?.id === SIDE_CHAT_PANEL && r.n > handledRequest) {
        handledRequest = r.n;
        asked = true;
        if (r.seed) void askAside(env, threadId, chat, r.seed);
      }
      // Take the caret when the side chat was just asked for, not when it only came along with a
      // thread being opened: then the thread's composer keeps it.
      queueMicrotask(() => {
        if (asked || !mainComposerFocused()) area?.focus();
      });
    }),
  );
  return (
    <>
      <Show when={list().length === 0}>
        <div class="aside-empty muted small">
          <p>Ask about this thread without interrupting it.</p>
          <p>Answers stay here unless you send them to the thread.</p>
        </div>
      </Show>
      <ul class="plain-list aside-list" ref={(el) => (scroller = el)}>
        <For each={ids()}>
          {(id) => {
            const exchange = createMemo<Exchange>((prev) => list().find((e) => e.id === id) ?? prev, list().find((e) => e.id === id)!);
            return (
              <ExchangeView
                env={env}
                threadId={threadId}
                exchange={exchange()}
                onDismiss={() => setList((l) => l.filter((x) => x.id !== id))}
                onSent={() => setList((l) => l.map((x) => (x.id === id ? { ...x, sent: true } : x)))}
              />
            );
          }}
        </For>
      </ul>
      <form
        class="aside-form"
        onSubmit={(ev) => {
          ev.preventDefault();
          ask();
        }}
      >
        <textarea
          ref={(el) => (area = el)}
          class="aside-input"
          aria-label="Side question"
          title="⌘⇧B switches between the side chat and the thread"
          placeholder={list().length ? "Follow up…" : "Ask about this thread…"}
          rows={1}
          value={draft()}
          onInput={(ev) => {
            setDraft(ev.currentTarget.value);
            grow();
          }}
          onKeyDown={(ev) => {
            if (ev.key === "Enter" && !ev.shiftKey && !ev.isComposing) {
              ev.preventDefault();
              ask();
            }
          }}
        />
        <button type="submit" class="aside-send-btn" disabled={!draft().trim()} aria-label="Ask" title="Ask (Enter)">
          <Icon name="arrow-up" size={14} />
        </button>
      </form>
    </>
  );
}

export function register(): void {
  registerPanel({ id: "fork-origin", slot: "thread-header", title: "Forked from", order: 10, component: ForkOrigin });
  registerPanel({ id: SIDE_CHAT_PANEL, slot: "thread-aside", title: "Side chat", order: 15, component: SideChat });
}
