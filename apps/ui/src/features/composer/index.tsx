import { createEffect, createSignal, onMount, For, on, onCleanup, Show } from "solid-js";
import { ActivityLine } from "../activity";
import type { Attachment, CommandInfo, QueueEntry, TurnInput } from "../../gen/proto";
import { utf8Length } from "../../lib/utf8";
import { clearComposerChips, composerChips, composerDraft, promptWithChips, removeComposerChip, setComposerDraft, takeComposerSeed } from "../../shell/composer-chips";
import { openAside, registerPanel, registerSettingsPage, type ThreadContext } from "../../shell/extensions";
import { isPhone } from "../../shell/layout";
import { prefs, updatePrefs } from "../../state/device";
import type { Environment } from "../../state/environment";
import { may, ROLE_HINT, ROLE_LABEL, roleIn } from "../../state/roles";
import { Button, Icon, Kbd, Select, TextArea, toast } from "../../ui";
import { Markdown } from "../transcript/Markdown";
import {
  applyCompletion,
  filterCommands,
  formatBytes,
  MAX_ATTACHMENTS,
  MAX_PROMPT_CHARS,
  PASTE_ATTACH_BYTES,
  pastedName,
  RECALL_IDLE,
  recallStep,
  triggerAt,
  type Trigger,
} from "./model";

export * from "./model";

interface Draft {
  id: number;
  name: string;
  mime: string;
  size: number;
  status: "uploading" | "ready" | "failed";
  attachment?: Attachment;
  error?: string;
}

let nextDraftId = 1;

/** A printable key with no modifier, pressed while nothing in particular has focus. */
export function typingStarts(e: KeyboardEvent): boolean {
  if (e.metaKey || e.ctrlKey || e.altKey || e.isComposing || e.key.length !== 1 || e.key === " ") return false;
  const active = document.activeElement;
  return !active || active === document.body || active.tagName === "MAIN" || !!active.closest?.(".thread-view, .page.home");
}

/**
 * Commands and skills the harness offers, cached per thread so switching back draws them at once;
 * refetched when a run starts (the session may have just begun).
 */
function useCommands(env: Environment, threadId: string) {
  const thread = env.thread(threadId);
  const key = `command.list:${threadId}`;
  createEffect(on(thread.activeRun, (run, prev) => run && run !== prev && env.invalidate(key), { defer: true }));
  return (): CommandInfo[] =>
    env.cached(key, async () => {
      try {
        const ok = await env.call({ type: "command.list", thread_id: threadId }, { quiet: true });
        return ok.type === "commands" ? ok.commands : [];
      } catch {
        return [];
      }
    }) ?? [];
}

function QueueRow(props: { env: Environment; threadId: string; entry: QueueEntry; index: number; count: number; order: () => string[] }) {
  const [editing, setEditing] = createSignal(false);
  const [text, setText] = createSignal(props.entry.input.text);
  const call = (rpc: Parameters<Environment["call"]>[0], what: string) => props.env.call(rpc).catch((e) => toast(`${what}: ${(e as Error).message}`, "warning"));
  const move = (delta: number) => {
    const order = [...props.order()];
    const [id] = order.splice(props.index, 1);
    order.splice(props.index + delta, 0, id!);
    void call({ type: "queue.reorder", thread_id: props.threadId, order }, "Reorder");
  };
  return (
    <li class="queue-entry" data-item={props.entry.item_id}>
      <Show
        when={editing()}
        fallback={
          <span class="queue-text" title={props.entry.input.text}>
            {props.entry.input.text || `${props.entry.input.attachments?.length ?? 0} attachment(s)`}
          </span>
        }
      >
        <form
          class="queue-edit"
          onSubmit={(e) => {
            e.preventDefault();
            void call({ type: "queue.edit", thread_id: props.threadId, item_id: props.entry.item_id, input: { ...props.entry.input, text: text() } }, "Edit").then(() => setEditing(false));
          }}
        >
          <input class="input" aria-label="Edit queued prompt" value={text()} onInput={(e) => setText(e.currentTarget.value)} />
          <Button size="sm" type="submit">
            Save
          </Button>
        </form>
      </Show>
      <span class="queue-actions">
        <Button size="sm" variant="ghost" aria-label="Move up" disabled={props.index === 0} onClick={() => move(-1)}>
          <Icon name="arrow-up" size={13} />
        </Button>
        <Button size="sm" variant="ghost" aria-label="Move down" disabled={props.index === props.count - 1} onClick={() => move(1)}>
          <Icon name="arrow-down" size={13} />
        </Button>
        <Button size="sm" variant="ghost" onClick={() => setEditing((v) => !v)}>
          {editing() ? "Cancel" : "Edit"}
        </Button>
        <Button size="sm" variant="ghost" onClick={() => void call({ type: "queue.send_now", thread_id: props.threadId, item_id: props.entry.item_id }, "Send now")}>
          Steer now
        </Button>
        <Button size="sm" variant="ghost" aria-label="Remove from queue" onClick={() => void call({ type: "queue.remove", thread_id: props.threadId, item_id: props.entry.item_id }, "Remove")}>
          <Icon name="close" size={13} />
        </Button>
      </span>
    </li>
  );
}

/** The side chat panel's id (registered by the fork feature; the shell opens it by id). */
const SIDE_CHAT_PANEL = "side-chat";

/**
 * The composer (R6 §3.15): markdown with preview, attachments uploaded on the bulk channel,
 * long pastes as files, `/` commands and `$` skills, queue vs steer, stop, prompt recall.
 */
function Composer(props: Partial<ThreadContext>) {
  const env = props.env!;
  const threadId = props.threadId!;
  const thread = env.thread(threadId);
  const commands = useCommands(env, threadId);
  // The thread's unsent text, kept across thread switches and reloads.
  const [text, setText] = createSignal(composerDraft(env.id, threadId));
  createEffect(() => setComposerDraft(env.id, threadId, text()));
  const [drafts, setDrafts] = createSignal<Draft[]>([]);
  const [busy, setBusy] = createSignal(false);
  const [preview, setPreview] = createSignal(false);
  const [trigger, setTrigger] = createSignal<Trigger | null>(null);
  const [menuIndex, setMenuIndex] = createSignal(0);
  const [dragging, setDragging] = createSignal(false);
  let recall = RECALL_IDLE;
  let plainPaste = false;
  let area!: HTMLTextAreaElement;
  let fileInput!: HTMLInputElement;

  const running = () => thread.activeRun() !== null;
  const matches = () => {
    const t = trigger();
    return t ? filterCommands(commands(), t) : [];
  };
  /** Context chips other features attached (diff line comments, SPEC §8). */
  const chips = () => composerChips(env.id, threadId);
  const uploading = () => drafts().some((d) => d.status === "uploading");
  const tooLong = () => text().length > MAX_PROMPT_CHARS;
  const canSend = () => !busy() && !uploading() && !tooLong() && (text().trim().length > 0 || chips().length > 0 || drafts().some((d) => d.status === "ready"));
  const pendingApproval = () => thread.requests().find((r) => r.kind !== "user-input" && r.kind !== "mcp-elicitation") ?? null;

  const setValue = (value: string, caret = value.length) => {
    setText(value);
    queueMicrotask(() => {
      area.value = value;
      area.setSelectionRange(caret, caret);
      updateTrigger();
    });
  };
  // A fork offers the prompt it was cut before; take it when nothing is typed yet.
  createEffect(() => {
    const seed = takeComposerSeed(env.id, threadId);
    if (seed !== undefined && !text().trim()) setValue(seed);
  });
  /** Ask a side question ("btw") with the thread's context; typed text becomes the question. */
  const askAside = () => {
    const q = text().trim();
    openAside(SIDE_CHAT_PANEL, q || undefined);
    if (q) setValue("");
  };
  const updateTrigger = () => {
    const t = triggerAt(area.value, area.selectionStart ?? area.value.length);
    setTrigger(t);
    setMenuIndex(0);
  };

  const attach = async (data: Uint8Array, name: string, mime: string) => {
    if (drafts().length >= MAX_ATTACHMENTS) {
      toast(`At most ${MAX_ATTACHMENTS} attachments per prompt.`, "warning");
      return;
    }
    const id = nextDraftId++;
    const type = mime || "application/octet-stream";
    setDrafts((list) => [...list, { id, name, mime: type, size: data.length, status: "uploading" }]);
    try {
      const blob = await env.upload(data, type);
      setDrafts((list) => list.map((d) => (d.id === id ? { ...d, status: "ready", attachment: { name, mime: type, blob } } : d)));
    } catch (e) {
      setDrafts((list) => list.map((d) => (d.id === id ? { ...d, status: "failed", error: (e as Error).message } : d)));
    }
  };
  const attachFiles = (files: Iterable<File>) => {
    for (const f of files) void f.arrayBuffer().then((buf) => attach(new Uint8Array(buf), f.name || "file", f.type));
  };

  const send = async (mode: "send" | "steer") => {
    if (!canSend()) return;
    const input: TurnInput = { text: promptWithChips(chips(), text()), attachments: drafts().flatMap((d) => (d.attachment ? [d.attachment] : [])) };
    if (input.attachments!.length === 0) delete input.attachments;
    setBusy(true);
    try {
      const ok = await env.call({ type: mode === "steer" && running() ? "turn.steer" : "turn.send", thread_id: threadId, input });
      if (ok.type === "turn_accepted" && ok.queued) toast("Queued behind the running turn.", "info", 2000);
      setValue("");
      setDrafts([]);
      clearComposerChips(env.id, threadId);
      recall = RECALL_IDLE;
    } catch (e) {
      toast(`Send failed: ${(e as Error).message}`, "warning");
    } finally {
      setBusy(false);
    }
  };
  const stop = () => env.call({ type: "turn.stop", thread_id: threadId, run_id: thread.activeRun() }).catch((e) => toast(`Stop: ${(e as Error).message}`, "warning"));
  const denyWithFeedback = async () => {
    const req = pendingApproval();
    if (!req || !text().trim()) return;
    try {
      await env.call({ type: "request.answer", thread_id: threadId, request_id: req.request_id, answer: { type: "approval", decision: "decline", feedback: text().trim() } });
      setValue("");
    } catch (e) {
      toast(`Deny: ${(e as Error).message}`, "warning");
    }
  };

  const complete = (c: CommandInfo) => {
    const t = trigger();
    if (!t) return;
    const r = applyCompletion(area.value, area.selectionStart ?? area.value.length, t, c.name);
    setValue(r.text, r.caret);
    setTrigger(null);
    area.focus();
  };

  const onKeyDown = (e: KeyboardEvent) => {
    if (e.isComposing) return;
    const mod = e.metaKey || e.ctrlKey;
    if (mod && e.shiftKey && e.key.toLowerCase() === "v") {
      plainPaste = true;
      return;
    }
    const menu = matches();
    if (trigger() && menu.length > 0) {
      if (e.key === "ArrowDown" || e.key === "ArrowUp") {
        e.preventDefault();
        setMenuIndex((i) => (i + (e.key === "ArrowDown" ? 1 : menu.length - 1)) % menu.length);
        return;
      }
      if (e.key === "Enter" || e.key === "Tab") {
        e.preventDefault();
        complete(menu[menuIndex()] ?? menu[0]!);
        return;
      }
      if (e.key === "Escape") {
        e.preventDefault();
        setTrigger(null);
        return;
      }
    }
    if (e.key === "Enter" && !e.shiftKey) {
      e.preventDefault();
      const steerDefault = prefs().enterWhileRunning === "steer";
      void send(mod !== steerDefault ? "steer" : "send");
      return;
    }
    if (e.key === "Escape" && running() && !text()) {
      e.preventDefault();
      void stop();
      return;
    }
    if ((e.key === "ArrowUp" || e.key === "ArrowDown") && !e.shiftKey && !mod) {
      const atEdge = e.key === "ArrowUp" ? !area.value.slice(0, area.selectionStart).includes("\n") : !area.value.slice(area.selectionEnd).includes("\n");
      if (!atEdge || (e.key === "ArrowUp" && recall.index === -1 && area.value !== "")) return;
      const r = recallStep(thread.userPrompts(), recall, e.key === "ArrowUp" ? "up" : "down", area.value);
      if (!r) return;
      e.preventDefault();
      recall = r.state;
      setValue(r.text);
    }
  };

  const onPaste = (e: ClipboardEvent) => {
    const dt = e.clipboardData;
    if (!dt) return;
    const files = [...dt.files];
    if (files.length > 0) {
      e.preventDefault();
      attachFiles(files);
      plainPaste = false;
      return;
    }
    const pasted = dt.getData("text/plain");
    if (!plainPaste && pasted && utf8Length(pasted) >= PASTE_ATTACH_BYTES) {
      e.preventDefault();
      const bytes = new TextEncoder().encode(pasted);
      void attach(bytes, pastedName(), "text/plain");
      toast(`Long paste attached as a file (${formatBytes(bytes.length)}). Use Mod+Shift+V to paste inline.`, "info", 3000);
    }
    plainPaste = false;
  };

  const focusComposer = (e: KeyboardEvent) => {
    if (e.target instanceof HTMLInputElement || e.target instanceof HTMLTextAreaElement || e.target instanceof HTMLSelectElement || (e.target as HTMLElement)?.isContentEditable) return;
    if (e.key === "/") {
      e.preventDefault();
      area.focus();
    } else if (typingStarts(e)) {
      // Typing with nothing focused goes to the composer; the key itself lands there too.
      area.focus();
    }
  };
  window.addEventListener("keydown", focusComposer);
  onCleanup(() => window.removeEventListener("keydown", focusComposer));
  // Opening a thread puts the caret in the composer (not on phones: it would pop the keyboard).
  onMount(() => {
    if (!isPhone() && !area.disabled) area.focus({ preventScroll: true });
  });

  const queue = () => thread.queue();
  const order = () => queue().map((q) => q.item_id);

  return (
    <div class="composer-wrap">
      <ActivityLine thread={thread} />
      <Show when={queue().length > 0}>
        <ol class="queue" aria-label="Queued prompts">
          <For each={queue()}>{(entry, i) => <QueueRow env={env} threadId={threadId} entry={entry} index={i()} count={queue().length} order={order} />}</For>
        </ol>
      </Show>
      <form
        class="composer"
        classList={{ "is-dragging": dragging() }}
        aria-label="Composer"
        onSubmit={(e) => {
          e.preventDefault();
          void send("send");
        }}
        onDragOver={(e) => {
          if (e.dataTransfer?.types.includes("Files")) {
            e.preventDefault();
            setDragging(true);
          }
        }}
        onDragLeave={() => setDragging(false)}
        onDrop={(e) => {
          setDragging(false);
          if (e.dataTransfer?.files.length) {
            e.preventDefault();
            attachFiles(e.dataTransfer.files);
          }
        }}
      >
        <div class="composer-tabs" role="tablist" aria-label="Composer view">
          <button type="button" role="tab" class="tab" aria-selected={!preview()} onClick={() => setPreview(false)}>
            Write
          </button>
          <button type="button" role="tab" class="tab" aria-selected={preview()} onClick={() => setPreview(true)}>
            Preview
          </button>
        </div>
        <Show when={chips().length > 0}>
          <ul class="composer-chips" aria-label="Attached context">
            <For each={chips()}>
              {(c) => (
                <li class="composer-chip" title={c.title ?? c.context} data-kind={c.kind}>
                  <span class="composer-chip-label">{c.label}</span>
                  <button type="button" class="composer-chip-remove" aria-label={`Remove ${c.label}`} onClick={() => removeComposerChip(env.id, threadId, c.id)}>
                    <Icon name="close" size={11} />
                  </button>
                </li>
              )}
            </For>
          </ul>
        </Show>
        <Show when={drafts().length > 0}>
          <ul class="attachments" aria-label="Attachments">
            <For each={drafts()}>
              {(d) => (
                <li class={`chip chip-${d.status}`} data-status={d.status} title={d.error ?? `${d.mime}, ${formatBytes(d.size)}`}>
                  <span class="chip-name">{d.name}</span>
                  <span class="chip-meta">{d.status === "uploading" ? "uploading…" : d.status === "failed" ? "failed" : formatBytes(d.size)}</span>
                  <button type="button" class="chip-remove" aria-label={`Remove ${d.name}`} onClick={() => setDrafts((l) => l.filter((x) => x.id !== d.id))}>
                    <Icon name="close" size={11} />
                  </button>
                </li>
              )}
            </For>
          </ul>
        </Show>
        <div class="composer-body">
          <Show when={preview()}>
            <div class="composer-preview">
              <Show when={text().trim()} fallback={<p class="muted">Nothing to preview.</p>}>
                <Markdown id={`composer-${threadId}`} text={text()} final={false} />
              </Show>
            </div>
          </Show>
          <TextArea
            ref={area}
            aria-label="Message"
            placeholder={running() ? "Queue a follow-up, or Mod+Enter to steer…" : "Ask the agent… (/ for commands, $ for skills)"}
            rows={isPhone() ? 1 : 3}
            hidden={preview()}
            value={text()}
            aria-invalid={tooLong()}
            onInput={(e) => {
              setText(e.currentTarget.value);
              updateTrigger();
            }}
            onClick={updateTrigger}
            onKeyDown={onKeyDown}
            onPaste={onPaste}
            onBlur={() => setTimeout(() => setTrigger(null), 150)}
          />
          <Show when={trigger() && matches().length > 0}>
            <ul class="command-menu" role="listbox" aria-label={trigger()!.char === "/" ? "Commands" : "Skills"}>
              <For each={matches()}>
                {(c, i) => (
                  <li
                    role="option"
                    class="command-option"
                    aria-selected={i() === menuIndex()}
                    onMouseDown={(e) => {
                      e.preventDefault();
                      complete(c);
                    }}
                  >
                    <span class="command-name">
                      {trigger()!.char}
                      {c.name}
                    </span>
                    <Show when={c.argument_hint}>
                      <span class="command-hint">{c.argument_hint}</span>
                    </Show>
                    <Show when={c.description}>
                      <span class="command-desc muted small">{c.description}</span>
                    </Show>
                  </li>
                )}
              </For>
            </ul>
          </Show>
        </div>
        <Show when={tooLong()}>
          <p class="field-error">
            {text().length.toLocaleString()} / {MAX_PROMPT_CHARS.toLocaleString()} characters. Attach long text as a file instead.
          </p>
        </Show>
        <div class="composer-actions">
          <input
            ref={fileInput}
            type="file"
            multiple
            hidden
            data-testid="attach-input"
            onChange={(e) => {
              if (e.currentTarget.files) attachFiles(e.currentTarget.files);
              e.currentTarget.value = "";
            }}
          />
          <Button size="sm" variant="ghost" onClick={() => fileInput.click()} aria-label="Attach files">
            <Icon name="clip" size={14} /> Attach
          </Button>
          <Button size="sm" variant="ghost" onClick={askAside} title="Ask a side question without interrupting the thread (Mod+Shift+B)" data-testid="composer-btw">
            btw
          </Button>
          <span class="muted small composer-hint">
            <Show
              when={running()}
              fallback={
                <>
                  <Kbd keys={["Enter"]} /> send · <Kbd keys={["Shift", "Enter"]} /> newline
                </>
              }
            >
              <Kbd keys={["Enter"]} /> {prefs().enterWhileRunning === "steer" ? "steer" : "queue"} · <Kbd keys={["Mod", "Enter"]} /> {prefs().enterWhileRunning === "steer" ? "queue" : "steer"}
            </Show>
          </span>
          <Show when={pendingApproval() && text().trim()}>
            <Button size="sm" variant="danger" onClick={() => void denyWithFeedback()}>
              Deny with this feedback
            </Button>
          </Show>
          <Show when={running()}>
            <Button size="sm" variant="danger" onClick={() => void stop()} title="Stop the running turn (Esc)">
              <Icon name="stop" size={12} /> Stop
            </Button>
            <Button size="sm" variant="secondary" disabled={!canSend()} onClick={() => void send("steer")}>
              Steer
            </Button>
          </Show>
          <Button type="submit" variant="primary" disabled={!canSend()}>
            {running() ? "Queue" : "Send"}
          </Button>
        </div>
      </form>
    </div>
  );
}

/**
 * Someone who joined a shared session without the prompt right (viewer, commenter, approver;
 * SPEC §10.3) gets a note instead of a composer; the daemon refuses their prompts anyway.
 */
function ComposerGate(props: Partial<ThreadContext>) {
  const role = () => {
    const w = props.env?.welcome() ?? null;
    return w && props.threadId ? roleIn(w, props.threadId) : undefined;
  };
  return (
    <Show
      when={role() === undefined || may(role() ?? null, "prompt")}
      fallback={
        <p class="composer-readonly muted small" data-testid="composer-readonly">
          {role() ? `You joined as ${ROLE_LABEL[role()!]}: you can ${ROLE_HINT[role()!]}, not prompt.` : "You are not a member of this session."}
        </p>
      }
    >
      <Composer {...props} />
    </Show>
  );
}

function ComposerSettings() {
  return (
    <Select
      label="Enter while a turn runs"
      value={prefs().enterWhileRunning}
      options={[
        { value: "queue", label: "Queue the prompt (Mod+Enter steers)" },
        { value: "steer", label: "Steer the running turn (Mod+Enter queues)" },
      ]}
      onChange={(v) => updatePrefs((p) => ({ ...p, enterWhileRunning: v }))}
    />
  );
}

export function register(): void {
  registerPanel({ id: "composer", slot: "thread-footer", title: "Composer", order: 30, component: ComposerGate });
  registerSettingsPage({ id: "composer", title: "Composer", scope: "device", order: 30, component: ComposerSettings });
}
