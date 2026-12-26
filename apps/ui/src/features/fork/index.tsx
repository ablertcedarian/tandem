import { A } from "@solidjs/router";
import { createEffect, createSignal, For, on, onCleanup, Show } from "solid-js";
import { threadPath } from "../../shell/context";
import { openAside, registerPanel, requestedAside, type ThreadContext } from "../../shell/extensions";
import type { Environment } from "../../state/environment";
import { Icon, toast, useShortcut } from "../../ui";
import { formatElapsed } from "../activity/model";
import { Markdown } from "../transcript/Markdown";
import { asideText, type Exchange, threadMessage } from "./model";

/**
 * Forks and side questions (SPEC M6): the "Forked from …" link in a fork's header, and the
 * side chat ("btw"), a right-hand panel that asks quick questions with the thread's context on
 * a throwaway fork of its session (`thread.aside`) without interrupting or appearing in the
 * thread. An answer can be dismissed or sent to the thread as a message. "Fork from here"
 * itself lives on transcript messages.
 */

export const SIDE_CHAT_PANEL = "side-chat";

/** Side chats outlive the panel being closed: one list per environment/thread for the page's life. */
const chats = new Map<string, ReturnType<typeof createSignal<Exchange[]>>>();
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

function chat(envId: string, threadId: string) {
  const key = `${envId}/${threadId}`;
  let c = chats.get(key);
  if (!c) chats.set(key, (c = createSignal<Exchange[]>([])));
  return c;
}

export async function askAside(env: Environment, threadId: string, question: string): Promise<void> {
  const [list, setList] = chat(env.id, threadId);
  const q = question.trim();
  if (!q) return;
  const id = ++nextExchange;
  const text = asideText(list(), q);
  setList((l) => [...l, { id, question: q, askedMs: Date.now() }]);
  const settle = (patch: Partial<Exchange>) => setList((l) => l.map((e) => (e.id === id ? { ...e, ...patch } : e)));
  try {
    const ok = await env.call({ type: "thread.aside", thread_id: threadId, text });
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
  return (
    <li class="aside-exchange" data-testid="aside-exchange">
      <div class="aside-question">{e().question}</div>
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

/** The side chat panel (`thread-aside`). */
function SideChat(props: Partial<ThreadContext>) {
  const env = props.env!;
  const threadId = props.threadId!;
  const [list, setList] = chat(env.id, threadId);
  const [draft, setDraft] = createSignal("");
  let area: HTMLTextAreaElement | undefined;
  let scroller: HTMLUListElement | undefined;
  const ask = () => {
    const q = draft();
    if (!q.trim()) return;
    setDraft("");
    if (area) area.style.height = "";
    void askAside(env, threadId, q);
  };
  const grow = () => {
    if (!area) return;
    area.style.height = "auto";
    area.style.height = `${Math.min(area.scrollHeight, 200)}px`;
  };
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
        if (r.seed) void askAside(env, threadId, r.seed);
      }
      // Take the caret when the side chat was just asked for, not when it only came along with a
      // thread being opened: then the thread's composer keeps it.
      queueMicrotask(() => {
        if (asked || !mainComposerFocused()) area?.focus();
      });
    }),
  );
  return (
    <div class="side-chat" data-testid="side-chat">
      <Show
        when={list().length > 0}
        fallback={
          <div class="aside-empty muted small">
            <p>Ask about this thread without interrupting it.</p>
            <p>Answers stay here unless you send them to the thread.</p>
          </div>
        }
      >
        <div class="aside-tools">
          <button type="button" class="link-button small" onClick={() => setList([])} data-testid="aside-clear">
            Clear
          </button>
        </div>
      </Show>
      <ul class="plain-list aside-list" ref={(el) => (scroller = el)}>
        <For each={list()}>
          {(e) => (
            <ExchangeView
              env={env}
              threadId={threadId}
              exchange={e}
              onDismiss={() => setList((l) => l.filter((x) => x.id !== e.id))}
              onSent={() => setList((l) => l.map((x) => (x.id === e.id ? { ...x, sent: true } : x)))}
            />
          )}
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
    </div>
  );
}

export function register(): void {
  registerPanel({ id: "fork-origin", slot: "thread-header", title: "Forked from", order: 10, component: ForkOrigin });
  registerPanel({ id: SIDE_CHAT_PANEL, slot: "thread-aside", title: "Side chat", order: 15, component: SideChat });
}
