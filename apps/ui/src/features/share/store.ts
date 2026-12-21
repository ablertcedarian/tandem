import { type Accessor, createSignal, type Setter } from "solid-js";
import type { Knock, MemberInfo, ShareSettings } from "../../gen/proto";
import type { Environment } from "../../state/environment";

/**
 * Per-environment sharing state the share panels have in common: knocks waiting for the owner
 * (they arrive once, on the owner's connections, SPEC §10.2) and each thread's members, fetched
 * with `member.list` and refetched when a membership event moves the thread's `shareEpoch`.
 */

interface EnvShare {
  knocks: Accessor<Knock[]>;
  setKnocks: Setter<Knock[]>;
  unsubscribe: () => void;
}

const envs = new Map<string, EnvShare>();

function forEnv(env: Environment): EnvShare {
  let s = envs.get(env.id);
  if (!s) {
    const [knocks, setKnocks] = createSignal<Knock[]>([]);
    const unsubscribe = env.onKnock((k) => setKnocks((l) => [...l.filter((x) => x.principal_id !== k.principal_id), k]));
    s = { knocks, setKnocks, unsubscribe };
    envs.set(env.id, s);
  }
  return s;
}

/** Knocks not answered yet on `env`, oldest first. */
export function knocksOf(env: Environment): Knock[] {
  return forEnv(env).knocks();
}

/** Starts listening for knocks on `env` (idempotent). */
export function watchKnocks(env: Environment): void {
  forEnv(env);
}

export function dropKnock(env: Environment, principalId: string): void {
  forEnv(env).setKnocks((l) => l.filter((k) => k.principal_id !== principalId));
}

export interface MemberList {
  members: MemberInfo[];
  share: ShareSettings;
}

const memberCache = new Map<string, { epoch: number; at: number; promise: Promise<MemberList> }>();

/** `member.list` for a thread, shared by the banner and the panel for one `shareEpoch`. */
export function loadMembers(env: Environment, threadId: string, epoch: number, force = false): Promise<MemberList> {
  const key = `${env.id}/${threadId}`;
  const hit = memberCache.get(key);
  if (!force && hit && hit.epoch === epoch && Date.now() - hit.at < 30_000) return hit.promise;
  const promise = env.call({ type: "member.list", thread_id: threadId }, { quiet: true }).then((r) => {
    if (r.type !== "members") throw new Error(`The machine sent an unexpected reply (${r.type}); it may run a different tandem version`);
    return { members: r.members, share: r.share ?? {} };
  });
  memberCache.set(key, { epoch, at: Date.now(), promise });
  promise.catch(() => memberCache.delete(key));
  return promise;
}
