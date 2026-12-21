import { createSignal, For, type JSX, Show } from "solid-js";
import { createStore } from "solid-js/store";
import type { ApprovalDecision, ElicitationAction, OpenRequest, RequestAnswer } from "../../gen/proto";
import { registerPanel, type ThreadContext } from "../../shell/extensions";
import type { Environment } from "../../state/environment";
import { RpcFailure } from "../../state/environment";
import type { ResolvedRequest } from "../../state/thread";
import { Button, EmptyState, Icon, toast } from "../../ui";
import { approvalOptions, buildInputAnswer, describeResolution, type Draft, emptyDraft, isApproval, KIND_LABEL } from "./model";

export { approvalOptions, buildInputAnswer, describeResolution, isApproval } from "./model";

/** Sends one answer; the first answer from any member or device wins (R6 §3.20). */
export async function answerRequest(env: Environment, threadId: string, req: OpenRequest, answer: RequestAnswer): Promise<boolean> {
  try {
    await env.call({ type: "request.answer", thread_id: threadId, request_id: req.request_id, answer }, { quiet: true });
    return true;
  } catch (e) {
    if (e instanceof RpcFailure && (e.error.code === "already_resolved" || e.error.code === "not_found")) {
      toast("Someone else answered this first.", "info");
    } else toast(`Could not send your answer: ${(e as Error).message}`, "warning");
    return false;
  }
}

function QuestionForm(props: { req: OpenRequest; busy: boolean; submit: (a: RequestAnswer) => void }) {
  const questions = () => props.req.questions ?? [];
  const [draft, setDraft] = createStore<Draft>(emptyDraft(questions()));
  const [missing, setMissing] = createSignal<string[]>([]);
  const toggle = (qid: string, label: string, multi: boolean) => {
    const cur = draft[qid]?.selected ?? [];
    const next = multi ? (cur.includes(label) ? cur.filter((l) => l !== label) : [...cur, label]) : [label];
    setDraft(qid, "selected", next);
    setMissing((m) => m.filter((id) => id !== qid));
  };
  const send = (e: SubmitEvent) => {
    e.preventDefault();
    const { answers, missing: m } = buildInputAnswer(questions(), draft);
    setMissing(m);
    if (m.length === 0) props.submit({ type: "input", answers });
  };
  return (
    <form class="question-form" onSubmit={send}>
      <For each={questions()}>
        {(q) => (
          <fieldset class="question" classList={{ "is-missing": missing().includes(q.id) }}>
            <legend>
              <Show when={q.header}>
                <span class="badge">{q.header}</span>{" "}
              </Show>
              {q.prompt}
            </legend>
            <For each={q.options ?? []}>
              {(o) => (
                <label class="choice">
                  <input
                    type={q.multi_select ? "checkbox" : "radio"}
                    name={`${props.req.request_id}-${q.id}`}
                    checked={(draft[q.id]?.selected ?? []).includes(o.label)}
                    onChange={() => toggle(q.id, o.label, !!q.multi_select)}
                  />
                  <span>
                    {o.label}
                    <Show when={o.description}>
                      <span class="muted small"> — {o.description}</span>
                    </Show>
                  </span>
                </label>
              )}
            </For>
            <Show when={q.allow_free_text !== false || (q.options ?? []).length === 0}>
              <input
                class="input"
                aria-label={`Answer: ${q.prompt}`}
                placeholder={(q.options ?? []).length ? "Or type your own answer" : "Your answer"}
                value={draft[q.id]?.text ?? ""}
                onInput={(e) => {
                  setDraft(q.id, "text", e.currentTarget.value);
                  setMissing((m) => m.filter((id) => id !== q.id));
                }}
              />
            </Show>
          </fieldset>
        )}
      </For>
      <div class="request-actions">
        <Button type="submit" variant="primary" size="sm" disabled={props.busy}>
          Submit answer
        </Button>
        <Button size="sm" variant="ghost" disabled={props.busy} onClick={() => props.submit({ type: "input", answers: {} })}>
          Skip
        </Button>
      </div>
    </form>
  );
}

function ElicitationForm(props: { req: OpenRequest; busy: boolean; submit: (a: RequestAnswer) => void }) {
  const [content, setContent] = createSignal("");
  const act = (action: ElicitationAction) => {
    let parsed: unknown = null;
    const raw = content().trim();
    if (action === "accept" && raw) {
      try {
        parsed = JSON.parse(raw);
      } catch {
        parsed = raw;
      }
    }
    props.submit({ type: "elicitation", action, content: parsed });
  };
  return (
    <div class="elicitation">
      <textarea
        class="input textarea"
        rows={2}
        aria-label="Response content"
        placeholder="Response (JSON or text), optional"
        value={content()}
        onInput={(e) => setContent(e.currentTarget.value)}
      />
      <div class="request-actions">
        <Button size="sm" variant="primary" disabled={props.busy} onClick={() => act("accept")}>
          Accept
        </Button>
        <Button size="sm" variant="danger" disabled={props.busy} onClick={() => act("decline")}>
          Decline
        </Button>
        <Button size="sm" variant="ghost" disabled={props.busy} onClick={() => act("cancel")}>
          Cancel
        </Button>
      </div>
    </div>
  );
}

/** One open request with every way to answer it (R6 §3.13). */
export function RequestCard(props: { env: Environment; threadId: string; req: OpenRequest }) {
  const [busy, setBusy] = createSignal(false);
  const [feedbackOpen, setFeedbackOpen] = createSignal(false);
  const [feedback, setFeedback] = createSignal("");
  const submit = async (answer: RequestAnswer) => {
    setBusy(true);
    const ok = await answerRequest(props.env, props.threadId, props.req, answer);
    // Keep the buttons disabled on success: the card leaves when request.resolved arrives.
    if (!ok) setBusy(false);
  };
  const decide = (decision: ApprovalDecision) => submit({ type: "approval", decision });
  return (
    <section class="request" data-kind={props.req.kind} data-request={props.req.request_id} aria-label={`${KIND_LABEL[props.req.kind]}: ${props.req.title}`}>
      <header class="request-header">
        <span class={`badge kind-${props.req.kind}`}>{KIND_LABEL[props.req.kind]}</span>
        <h3 class="request-title">{props.req.title}</h3>
      </header>
      <Show when={props.req.full_access_override}>
        {(o) => (
          <p class="request-note">
            {o() === "ask_rule" ? "Asked despite full access: one of your rules says to ask." : "Asked despite full access: the provider requires a check."}
          </p>
        )}
      </Show>
      <Show when={props.req.detail}>
        <pre class="request-detail">{props.req.detail}</pre>
      </Show>
      <Show when={props.req.kind === "user-input"}>
        <QuestionForm req={props.req} busy={busy()} submit={submit} />
      </Show>
      <Show when={props.req.kind === "mcp-elicitation"}>
        <ElicitationForm req={props.req} busy={busy()} submit={submit} />
      </Show>
      <Show when={isApproval(props.req.kind)}>
        <div class="request-actions">
          <For each={approvalOptions(props.req)}>
            {(o) => (
              <Button
                variant={o.decision === "decline" || o.decision === "cancel" ? "danger" : o.decision === "accept" ? "primary" : "secondary"}
                size="sm"
                disabled={busy()}
                title={o.warning ?? undefined}
                onClick={() => decide(o.decision)}
              >
                {o.label}
                <Show when={o.warning}>
                  {" "}
                  <Icon name="warning" size={13} />
                </Show>
              </Button>
            )}
          </For>
          <Button size="sm" variant="ghost" disabled={busy()} aria-expanded={feedbackOpen()} onClick={() => setFeedbackOpen((v) => !v)}>
            Deny with feedback…
          </Button>
        </div>
        <Show when={feedbackOpen()}>
          <form
            class="feedback-form"
            onSubmit={(e) => {
              e.preventDefault();
              if (feedback().trim()) void submit({ type: "approval", decision: "decline", feedback: feedback().trim() });
            }}
          >
            <input
              class="input"
              aria-label="Feedback for the agent"
              placeholder="Tell the agent what to do instead"
              value={feedback()}
              onInput={(e) => setFeedback(e.currentTarget.value)}
            />
            <Button type="submit" size="sm" variant="danger" disabled={busy() || !feedback().trim()}>
              Deny and send
            </Button>
          </form>
        </Show>
      </Show>
    </section>
  );
}

function ResolvedLine(props: { r: ResolvedRequest }) {
  return (
    <li class={`resolved resolved-${props.r.resolution.type}`} data-request={props.r.request.request_id}>
      <span class="muted">{props.r.request.title}</span> — <strong>{describeResolution(props.r.resolution)}</strong>
    </li>
  );
}

function Requests(props: Partial<ThreadContext> & { recent: number; empty?: JSX.Element }) {
  const thread = () => props.env!.thread(props.threadId!);
  const recent = () => (props.recent > 0 ? thread().resolved().slice(-props.recent) : []);
  return (
    <>
      <For each={thread().requests()}>{(req) => <RequestCard env={props.env!} threadId={props.threadId!} req={req} />}</For>
      <Show when={recent().length > 0}>
        <ul class="resolved-list" aria-label="Recently answered">
          <For each={recent()}>{(r) => <ResolvedLine r={r} />}</For>
        </ul>
      </Show>
      <Show when={thread().requests().length === 0 && recent().length === 0}>{props.empty}</Show>
    </>
  );
}

/**
 * Approvals and questions are always shown, docked above the composer (R6 §3.13), with the
 * last few answers so everyone sees which answer won.
 */
function RequestDock(props: Partial<ThreadContext>) {
  const thread = () => props.env!.thread(props.threadId!);
  const visible = () => thread().requests().length > 0 || (thread().activeRun() !== null && thread().resolved().length > 0);
  return (
    <Show when={visible()}>
      <div class="request-dock" aria-label="Waiting for you" role="region">
        <Requests {...props} recent={thread().activeRun() !== null ? 3 : 0} />
      </div>
    </Show>
  );
}

function ApprovalsAside(props: Partial<ThreadContext>) {
  return (
    <div class="panel">
      <Requests {...props} recent={20} empty={
          <EmptyState compact title="All clear">
            Nothing is waiting for you.
          </EmptyState>
        } />
    </div>
  );
}

export function register(): void {
  registerPanel({ id: "request-dock", slot: "thread-footer", title: "Requests", order: 10, component: RequestDock });
  registerPanel({ id: "approvals", slot: "thread-aside", title: "Approvals", order: 10, component: ApprovalsAside });
}
