import { createMemo, createResource, createSignal, For, onCleanup, Show } from "solid-js";
import type { InviteInfo, Knock, MemberInfo, Role } from "../../gen/proto";
import { useEnvironments } from "../../shell/context";
import { registerPanel, type ThreadContext } from "../../shell/extensions";
import type { Environment } from "../../state/environment";
import { RpcFailure } from "../../state/environment";
import { displayName, may, ROLE_HINT, ROLE_LABEL, roleIn } from "../../state/roles";
import { Button, Dialog, Input, toast } from "../../ui";
import { PersonName, ShareBanner } from "./banner";
import { needsRoute, RouteSetup } from "./route-setup";
import { linkRoutesOf } from "../network/model";
import { RouteList } from "../network/routes";
import {
  CAP_AXES,
  CAP_LABEL,
  CAP_LEVELS,
  capSummary,
  consumerAccount,
  formatTokens,
  INVITE_DEFAULTS,
  INVITE_MAX_USES,
  INVITE_ROLES,
  type InviteForm,
  inviteFormError,
  inviteRpc,
  liveInvites,
  mustKnock,
  NON_OWNER_DEFAULT,
  otherPeers,
  parseQuota,
  quotaSummary,
  remaining,
  shareMembers,
  TTL_CHOICES,
  withAxis,
} from "./model";
import { dropKnock, knocksOf, loadMembers, watchKnocks } from "./store";

/**
 * Sharing a session (SPEC §10.2-10.5, desktop owner side): invites (role, uses, expiry, knock)
 * with the consumer-subscription warning, knocks to approve, members with roles, caps, quotas
 * and usage, the PTY-view switch, stop sharing; the "shared, N watching" banner with presence
 * and the taint indicator; a non-owner sees what it joined as and who is here.
 */

function message(e: unknown): string {
  if (e instanceof RpcFailure && e.error.code === "unimplemented") return "This daemon does not support sharing yet.";
  return e instanceof Error ? e.message : String(e);
}

const now = () => Date.now();

function useClock(ms = 1000) {
  const [t, setT] = createSignal(now());
  const h = setInterval(() => setT(now()), ms);
  onCleanup(() => clearInterval(h));
  return t;
}

function InviteDialog(props: { env: Environment; threadId: string; open: boolean; onClose: () => void; onCreated: () => void }) {
  const [form, setForm] = createSignal<InviteForm>({ ...INVITE_DEFAULTS });
  const [link, setLink] = createSignal<string | null>(null);
  const [needsRelay, setNeedsRelay] = createSignal(false);
  const [busy, setBusy] = createSignal(false);
  const error = () => inviteFormError(form());
  const set = (p: Partial<InviteForm>) => setForm((f) => ({ ...f, ...p }));
  const close = () => {
    setLink(null);
    setForm({ ...INVITE_DEFAULTS });
    props.onClose();
  };
  const create = async () => {
    setBusy(true);
    try {
      const r = await props.env.call(inviteRpc(props.threadId, form()), { quiet: true });
      if (r.type === "invite") {
        setLink(r.invite.link ?? null);
        props.onCreated();
      }
    } catch (e) {
      if (needsRoute(e)) setNeedsRelay(true);
      else toast(message(e), "error");
    } finally {
      setBusy(false);
    }
  };
  const copy = async () => {
    const l = link();
    if (!l) return;
    try {
      await navigator.clipboard.writeText(l);
      toast("Invite link copied", "success");
    } catch {
      toast("Copy failed: select the link and copy it", "warning");
    }
  };
  return (
    <Dialog
      open={props.open}
      onClose={close}
      title="Invite people"
      footer={
        <Show
          when={!link()}
          fallback={
            <Button variant="primary" onClick={close}>
              Done
            </Button>
          }
        >
          <Button variant="ghost" onClick={close}>
            Cancel
          </Button>
          <Button variant="primary" disabled={!!error() || busy() || needsRelay()} onClick={() => void create()} data-testid="invite-create">
            Create link
          </Button>
        </Show>
      }
    >
      <Show
        when={link()}
        fallback={
          <div class="form invite-form">
            <Show when={needsRelay()}>
              <RouteSetup
                env={props.env}
                what="Invite links"
                onReady={() => {
                  setNeedsRelay(false);
                  void create();
                }}
              />
            </Show>
            <fieldset class="radio-group">
              <legend>Role</legend>
              <For each={INVITE_ROLES}>
                {(r) => (
                  <label class="radio">
                    <input type="radio" name="invite-role" value={r} checked={form().role === r} onChange={() => set({ role: r, knock: mustKnock(r) || form().knock })} />
                    <span>
                      <strong>{ROLE_LABEL[r]}</strong> <span class="muted small">{ROLE_HINT[r]}</span>
                    </span>
                  </label>
                )}
              </For>
            </fieldset>
            <div class="row">
              <Input
                label="Uses"
                type="number"
                min={1}
                max={INVITE_MAX_USES}
                value={String(form().maxUses)}
                onInput={(e) => set({ maxUses: Number(e.currentTarget.value) })}
              />
              <label class="field">
                <span class="field-label">Expires after</span>
                <select class="input" aria-label="Expires after" value={String(form().ttlSecs)} onChange={(e) => set({ ttlSecs: Number(e.currentTarget.value) })}>
                  <For each={TTL_CHOICES}>{(c) => <option value={c.value}>{c.label}</option>}</For>
                </select>
              </label>
            </div>
            <label class="checkbox">
              <input type="checkbox" checked={mustKnock(form().role) || form().knock} disabled={mustKnock(form().role)} onChange={(e) => set({ knock: e.currentTarget.checked })} />
              Knock: I approve each person before they join
            </label>
            <Show when={mustKnock(form().role)}>
              <p class="muted small">Drivers and approvers always knock.</p>
            </Show>
            <Show when={error()}>
              <p class="field-error">{error()}</p>
            </Show>
          </div>
        }
      >
        {(l) => (
          <div class="form invite-link">
            <p class="small">Send this link to the person you invite. It holds the secret, so it is shown once; anyone with it can knock.</p>
            <textarea class="input mono" readonly rows={3} aria-label="Invite link" data-testid="invite-link" value={l()} onFocus={(e) => e.currentTarget.select()} />
            <p class="small">It reaches this daemon by:</p>
            <RouteList routes={linkRoutesOf(l())} testid="invite-routes" />
            <Show when={!linkRoutesOf(l()).some((r) => r.kind === "relay")}>
              <p class="muted small">No relay: the invitee opens it in the tandem app (desktop or phone) on a network that reaches one of these routes.</p>
            </Show>
            <Button size="sm" variant="secondary" onClick={() => void copy()}>
              Copy link
            </Button>
          </div>
        )}
      </Show>
    </Dialog>
  );
}

function InviteRow(props: { env: Environment; invite: InviteInfo; clock: () => number; onChange: () => void }) {
  const revoke = async () => {
    try {
      await props.env.call({ type: "invite.revoke", invite_id: props.invite.invite_id });
      props.onChange();
    } catch (e) {
      toast(message(e), "error");
    }
  };
  return (
    <li class="row invite-row" data-invite={props.invite.invite_id}>
      <span class="badge">{ROLE_LABEL[props.invite.role]}</span>
      <span class="muted small">
        {props.invite.uses}/{props.invite.max_uses} used · expires {remaining(props.invite.expires_ms, props.clock())}
        {props.invite.knock ? " · knock" : ""}
      </span>
      <Button size="sm" variant="ghost" onClick={() => void revoke()}>
        Revoke
      </Button>
    </li>
  );
}

function MemberRow(props: { env: Environment; member: MemberInfo; onChange: () => void; open: boolean; setOpen: (open: boolean) => void }) {
  const m = () => props.member;
  const open = () => props.open;
  const setOpen = (f: (o: boolean) => boolean) => props.setOpen(f(props.open));
  const [turns, setTurns] = createSignal(m().quota?.turns_per_hour?.toString() ?? "");
  const [tokens, setTokens] = createSignal(m().quota?.tokens_per_day?.toString() ?? "");
  const quota = () => parseQuota(turns(), tokens());
  const act = async (f: () => Promise<unknown>) => {
    try {
      await f();
      props.onChange();
    } catch (e) {
      toast(message(e), "error");
    }
  };
  const name = () => displayName(m().principal.name);
  return (
    <li class="member" data-member={name()}>
      <div class="row">
        <span class={`dot dot-${m().online ? "connected" : "offline"}`} title={m().online ? "online" : "offline"} />
        <PersonName name={m().principal.name} />
        <span class="badge" title={m().principal.kind === "guest" ? "Ends with the invite" : "Enrolled device; persistent"}>
          {m().principal.kind === "guest" ? "guest" : "member"}
        </span>
        <select
          class="input input-sm"
          aria-label={`Role of ${name()}`}
          value={m().role}
          onChange={(e) => void act(() => props.env.call({ type: "member.set_role", member_id: m().member_id, role: e.currentTarget.value as Role }))}
        >
          <For each={INVITE_ROLES}>{(r) => <option value={r}>{ROLE_LABEL[r]}</option>}</For>
        </select>
        <Button size="sm" variant="ghost" aria-expanded={open()} onClick={() => setOpen((o) => !o)}>
          Limits
        </Button>
        <Button
          size="sm"
          variant="danger"
          aria-label={`Remove ${name()}`}
          onClick={() => void act(() => props.env.call({ type: "member.remove", member_id: m().member_id }))}
        >
          Remove
        </Button>
      </div>
      <p class="muted small member-usage">
        {m().usage ? `${m().usage!.turns_last_hour} turns last hour · ${formatTokens(m().usage!.tokens_today)} tokens today` : "no usage yet"} · quota{" "}
        {quotaSummary(m().quota)} · cap {capSummary(m().cap)}
      </p>
      <Show when={open()}>
        <div class="member-limits form">
          <For each={CAP_AXES}>
            {(axis) => (
              <label class="field field-inline">
                <span class="field-label">{axis.label}</span>
                <select
                  class="input input-sm"
                  aria-label={`${axis.label} for ${name()}`}
                  value={(m().cap ?? NON_OWNER_DEFAULT)[axis.key]}
                  onChange={(e) =>
                    void act(() =>
                      props.env.call({ type: "member.set_cap", member_id: m().member_id, cap: withAxis(m().cap, axis.key, e.currentTarget.value as never) }),
                    )
                  }
                >
                  <For each={CAP_LEVELS}>{(l) => <option value={l}>{CAP_LABEL[l]}</option>}</For>
                </select>
              </label>
            )}
          </For>
          <div class="row">
            <Input label="Turns per hour" placeholder="unlimited" value={turns()} onInput={(e) => setTurns(e.currentTarget.value)} />
            <Input label="Tokens per day" placeholder="unlimited" value={tokens()} onInput={(e) => setTokens(e.currentTarget.value)} />
          </div>
          <Show when={typeof quota() === "string"}>
            <p class="field-error">{quota() as string}</p>
          </Show>
          <Button
            size="sm"
            variant="secondary"
            disabled={typeof quota() === "string"}
            onClick={() => {
              const q = quota();
              if (typeof q !== "string") void act(() => props.env.call({ type: "member.set_quota", member_id: m().member_id, quota: q }));
            }}
          >
            Save quota
          </Button>
        </div>
      </Show>
    </li>
  );
}

function OwnerShare(props: { env: Environment; threadId: string }) {
  const env = props.env;
  const thread = env.thread(props.threadId);
  const clock = useClock(5000);
  const [inviting, setInviting] = createSignal(false);
  const [bump, setBump] = createSignal(0);
  const [members, { refetch: refetchMembers }] = createResource(
    () => (env.state() === "connected" ? { epoch: thread.shareEpoch(), bump: bump() } : false),
    (k) => loadMembers(env, props.threadId, k.epoch, k.bump > 0),
  );
  const [invites, { refetch: refetchInvites }] = createResource(
    () => (env.state() === "connected" ? bump() + 1 : false),
    () => env.call({ type: "invite.list" }, { quiet: true }).then((r) => (r.type === "invites" ? r.invites : [])),
  );
  const [accounts] = createResource(
    () => (env.state() === "connected" ? 1 : false),
    () =>
      env
        .call({ type: "account.list" }, { quiet: true })
        .then((r) => (r.type === "accounts" ? r.accounts : []))
        .catch(() => []),
  );
  const changed = () => setBump((n) => n + 1);
  const account = () => {
    const id = thread.summary()?.selection.account_id;
    const harness = thread.summary()?.selection.harness.kind;
    return (accounts() ?? []).find((a) => (id ? a.account_id === id : a.is_default && a.harness.kind === harness));
  };
  const people = createMemo(() => shareMembers(members()?.members ?? []));
  // Rows are rebuilt on every refetch; which ones have their limits open survives that.
  const [limitsOpen, setLimitsOpen] = createSignal<ReadonlySet<string>>(new Set());
  const ptyView = () => thread.ptyView() ?? members()?.share.pty_view ?? false;
  const knocks = () => knocksOf(env).filter((k) => (invites() ?? []).some((i) => i.invite_id === k.invite_id && i.threads.includes(props.threadId)));
  const [confirmStop, setConfirmStop] = createSignal(false);
  const stop = async () => {
    setConfirmStop(false);
    try {
      await env.call({ type: "share.stop", thread_id: props.threadId });
      toast("Sharing stopped: everyone else was removed and the invites revoked.", "success");
      changed();
    } catch (e) {
      toast(message(e), "error");
    }
  };
  const setPtyView = async (allowed: boolean) => {
    try {
      await env.call({ type: "share.pty_view", thread_id: props.threadId, allowed });
      changed();
    } catch (e) {
      toast(message(e), "error");
    }
  };
  return (
    <div class="panel share-panel" data-testid="share-panel">
      <Show when={consumerAccount(account())}>
        <p class="warning small" data-testid="consumer-warning">
          This session runs on {account() ? `“${account()!.label}”, a personal subscription` : "your default login"}. Letting others prompt it can conflict with the
          provider's terms; prefer an API-key or team account for shared sessions, and set quotas below.
        </p>
      </Show>
      <div class="row">
        <Button variant="primary" size="sm" onClick={() => setInviting(true)} data-testid="invite-open">
          Invite people…
        </Button>
        <a class="small" href={`/settings/audit?thread=${encodeURIComponent(props.threadId)}`}>
          Audit log
        </a>
      </div>
      <InviteDialog
        env={env}
        threadId={props.threadId}
        open={inviting()}
        onClose={() => setInviting(false)}
        onCreated={() => {
          changed();
          void refetchInvites();
        }}
      />
      <Show when={knocks().length > 0}>
        <h3>Waiting to join</h3>
        <ul class="plain-list">
          <For each={knocks()}>{(k) => <KnockInline env={env} knock={k} onDone={changed} />}</For>
        </ul>
      </Show>
      <h3>People</h3>
      <ul class="plain-list members" data-testid="members">
        <For each={people()} fallback={<li class="muted small">Only you. Invite someone to watch, prompt or approve.</li>}>
          {(m) => (
            <MemberRow
              env={env}
              member={m}
              open={limitsOpen().has(m.member_id)}
              setOpen={(o) =>
                setLimitsOpen((cur) => {
                  const next = new Set(cur);
                  if (o) next.add(m.member_id);
                  else next.delete(m.member_id);
                  return next;
                })
              }
              onChange={() => {
                changed();
                void refetchMembers();
              }}
            />
          )}
        </For>
      </ul>
      <Show when={liveInvites(invites() ?? [], props.threadId, clock()).length > 0}>
        <h3>Open invites</h3>
        <ul class="plain-list">
          <For each={liveInvites(invites() ?? [], props.threadId, clock())}>{(i) => <InviteRow env={env} invite={i} clock={clock} onChange={changed} />}</For>
        </ul>
      </Show>
      <h3>Session</h3>
      <label class="checkbox" title="Members may watch the agent's terminals of this session; they can never type into them.">
        <input type="checkbox" checked={ptyView()} onChange={(e) => void setPtyView(e.currentTarget.checked)} data-testid="pty-view" />
        Let members watch the agent's terminals (view only)
      </label>
      <p class="muted small">Others see a redacted view: secrets, env dumps, account ids, MCP configs and paths outside the worktree are masked on a best-effort basis.</p>
      <Show
        when={confirmStop()}
        fallback={
          <Button size="sm" variant="danger" disabled={people().length === 0 && liveInvites(invites() ?? [], props.threadId, clock()).length === 0} onClick={() => setConfirmStop(true)}>
            Stop sharing
          </Button>
        }
      >
        <div class="row">
          <span class="small">Remove everyone else and revoke every invite?</span>
          <Button size="sm" variant="danger" onClick={() => void stop()}>
            Stop sharing
          </Button>
          <Button size="sm" variant="ghost" onClick={() => setConfirmStop(false)}>
            Keep
          </Button>
        </div>
      </Show>
    </div>
  );
}

function GuestShare(props: { env: Environment; threadId: string }) {
  const thread = props.env.thread(props.threadId);
  const role = () => roleIn(props.env.welcome(), props.threadId);
  const peers = () => otherPeers(thread.presence(), props.env.welcome()?.principal.id);
  return (
    <div class="panel share-panel" data-testid="share-panel">
      <Show when={role()} fallback={<p class="muted">You are not a member of this session.</p>}>
        {(r) => (
          <p>
            You joined as <strong>{ROLE_LABEL[r()]}</strong>: you can {ROLE_HINT[r()]}.
            {may(r(), "prompt") ? " Your prompts run with the limits the owner set for you." : ""}
          </p>
        )}
      </Show>
      <h3>Here now</h3>
      <ul class="plain-list">
        <For each={peers()} fallback={<li class="muted small">Nobody else right now.</li>}>
          {(p) => (
            <li>
              <bdi>{p.label}</bdi>
              {p.typing ? " · typing…" : ""}
            </li>
          )}
        </For>
      </ul>
    </div>
  );
}

function SharePanel(props: Partial<ThreadContext>) {
  return (
    <Show when={props.env && props.threadId ? { env: props.env, threadId: props.threadId } : null} keyed>
      {(c) => (
        <Show when={roleIn(c.env.welcome(), c.threadId) === "owner"} fallback={<GuestShare env={c.env} threadId={c.threadId} />}>
          <OwnerShare env={c.env} threadId={c.threadId} />
        </Show>
      )}
    </Show>
  );
}

async function answerKnock(env: Environment, k: Knock, admit: boolean, persistent: boolean): Promise<boolean> {
  try {
    await env.call({ type: "invite.admit", invite_id: k.invite_id, principal_id: k.principal_id, admit, persistent });
    toast(admit ? `${displayName(k.name)} joined as ${ROLE_LABEL[k.requested_role]}` : `Refused ${displayName(k.name)}`, admit ? "success" : "info");
    return true;
  } catch (e) {
    toast(message(e), "error");
    return false;
  } finally {
    dropKnock(env, k.principal_id);
  }
}

function KnockInline(props: { env: Environment; knock: Knock; onDone: () => void }) {
  return (
    <li class="row knock-row">
      <PersonName name={props.knock.name} />
      <span class="badge">{ROLE_LABEL[props.knock.requested_role]}</span>
      <Button size="sm" variant="primary" onClick={() => void answerKnock(props.env, props.knock, true, false).then(props.onDone)}>
        Admit
      </Button>
      <Button size="sm" variant="ghost" onClick={() => void answerKnock(props.env, props.knock, false, false).then(props.onDone)}>
        Refuse
      </Button>
    </li>
  );
}

/** Knock approval prompt (SPEC §10.2): shown on every owner window, whichever page is open. */
function KnockPrompt(props: { env: Environment }) {
  watchKnocks(props.env);
  const first = () => knocksOf(props.env)[0] ?? null;
  const [persistent, setPersistent] = createSignal(false);
  const [busy, setBusy] = createSignal(false);
  // Which session the invite opens, so the owner knows what they let someone into.
  const [where] = createResource(first, (k) =>
    props.env
      .call({ type: "invite.list" }, { quiet: true })
      .then((r) => {
        const inv = r.type === "invites" ? r.invites.find((i) => i.invite_id === k.invite_id) : undefined;
        const titles = (inv?.threads ?? []).map((t) => props.env.allThreads().find((s) => s.thread_id === t)?.title ?? "a session");
        return titles.length ? titles.map((t) => `“${t}”`).join(", ") : props.env.label;
      })
      .catch(() => props.env.label),
  );
  const answer = async (admit: boolean) => {
    const k = first();
    if (!k) return;
    setBusy(true);
    await answerKnock(props.env, k, admit, persistent());
    setPersistent(false);
    setBusy(false);
  };
  return (
    <Show when={first()} keyed>
      {(k) => (
        <Dialog
          open
          onClose={() => dropKnock(props.env, k.principal_id)}
          title="Someone wants to join"
          footer={
            <>
              <Button variant="ghost" disabled={busy()} onClick={() => void answer(false)}>
                Refuse
              </Button>
              <Button variant="primary" disabled={busy()} onClick={() => void answer(true)} data-testid="knock-admit">
                Admit
              </Button>
            </>
          }
        >
          <div class="knock" data-testid="knock-prompt">
            <p>
              <strong>
                <PersonName name={k.name} />
              </strong>{" "}
              asks to join {where() ?? props.env.label} as <strong>{ROLE_LABEL[k.requested_role]}</strong> ({ROLE_HINT[k.requested_role]}).
            </p>
            <p class="muted small">
              Device: <bdi>{displayName(k.device?.name, "unknown")}</bdi> ({k.device?.platform ?? "?"}) — what the device says, not verified.
              <Show when={k.key_fingerprint}>
                {" "}
                Key <code>{k.key_fingerprint}</code>.
              </Show>
            </p>
            <label class="checkbox">
              <input type="checkbox" checked={persistent()} onChange={(e) => setPersistent(e.currentTarget.checked)} />
              Keep access after this session (enroll as a member)
            </label>
            <Show when={knocksOf(props.env).length > 1}>
              <p class="muted small">{knocksOf(props.env).length - 1} more waiting.</p>
            </Show>
          </div>
        </Dialog>
      )}
    </Show>
  );
}

function KnockPrompts() {
  const envs = useEnvironments();
  return (
    <For each={envs.list()}>
      {(env) => (
        <Show when={env.welcome() && roleIn(env.welcome(), "") === "owner"}>
          <KnockPrompt env={env} />
        </Show>
      )}
    </For>
  );
}

export function register(): void {
  registerPanel({ id: "share", slot: "thread-aside", title: "Share", order: 30, component: SharePanel });
  registerPanel({ id: "share-banner", slot: "thread-main", title: "Sharing", order: 10, component: ShareBanner });
  registerPanel({ id: "knock-prompts", slot: "sidebar", title: "Knocks", order: 0, component: KnockPrompts });
}
