/// <reference lib="webworker" />
import { unpackBatch } from "./batch";
import { decodePayload } from "./codec";
import { DevWsLink } from "./devws";
import { decodeBatch } from "./ingest";
import { scanStamps } from "./perf";
import type { FromWorker, ToWorker } from "./worker-protocol";

/**
 * Decode worker (SPEC §12): turns L3 payload batches into decoded, delta-coalesced message
 * batches so JSON parsing never runs on the UI thread. Payloads that arrive in one burst of
 * socket tasks leave as one batch; the main thread then applies batches once per frame.
 */

declare const self: DedicatedWorkerGlobalScope;

const links = new Map<string, DevWsLink>();
/** bench/ui only: stamp arrivals, reported with each flush. Off (and free) otherwise. */
let perf: [number, number][] | null = null;
const pending = new Map<string, Uint8Array[]>();
let flushScheduled = false;

function post(msg: FromWorker): void {
  self.postMessage(msg);
}

function enqueue(env: string, payload: Uint8Array): void {
  if (perf) scanStamps(payload, performance.timeOrigin + performance.now(), perf);
  let q = pending.get(env);
  if (!q) pending.set(env, (q = []));
  q.push(payload);
  if (!flushScheduled) {
    flushScheduled = true;
    setTimeout(flush, 0);
  }
}

function flush(): void {
  flushScheduled = false;
  const receivedMs = performance.timeOrigin + performance.now();
  for (const [env, payloads] of pending) {
    const { msgs, errors } = decodeBatch(payloads);
    post({ t: "batch", env, msgs, errors, receivedMs });
  }
  pending.clear();
  if (perf && perf.length > 0) {
    post({ t: "perf_arrivals", env: "", arrivals: perf });
    perf = [];
  }
}

self.onmessage = (ev: MessageEvent<ToWorker>) => {
  const m = ev.data;
  switch (m.t) {
    case "payloads":
      for (const p of m.payloads) enqueue(m.env, new Uint8Array(p));
      return;
    case "packed": {
      let payloads: Uint8Array[];
      try {
        payloads = unpackBatch(m.buf);
      } catch (e) {
        post({ t: "batch", env: m.env, msgs: [], errors: [(e as Error).message], receivedMs: Date.now() });
        return;
      }
      for (const p of payloads) enqueue(m.env, p);
      return;
    }
    case "link_status":
      flush();
      post({ t: "status", env: m.env, status: m.status, reason: m.reason });
      return;
    case "connect": {
      links.get(m.env)?.close();
      post({ t: "status", env: m.env, status: "connecting" });
      const link = new DevWsLink(m.url, m.token, {
        payload: (bytes) => enqueue(m.env, bytes),
        open: () => post({ t: "status", env: m.env, status: "open" }),
        closed: (reason) => {
          if (links.get(m.env) === link) links.delete(m.env);
          flush();
          post({ t: "status", env: m.env, status: "closed", reason });
        },
        rtt: (millis) => post({ t: "rtt", env: m.env, millis }),
        channelOpened: (label) => post({ t: "chan_open", env: m.env, label }),
        channelData: (label, bytes) => {
          // Order with the L3 stream: a reply naming this channel may still sit in `pending`.
          flush();
          // A copy: the payload may share its buffer with frames still being reassembled.
          const data = bytes.slice().buffer;
          self.postMessage({ t: "chan_data", env: m.env, label, data } satisfies FromWorker, [data]);
        },
        channelClosed: (label) => post({ t: "chan_closed", env: m.env, label }),
      });
      links.set(m.env, link);
      return;
    }
    case "send":
      links.get(m.env)?.sendMsg(m.msg);
      return;
    case "disconnect":
      links.get(m.env)?.close();
      return;
    case "chan_send":
      links.get(m.env)?.sendOn(m.label, new Uint8Array(m.data));
      return;
    case "chan_ack":
      links.get(m.env)?.consumed(m.label, m.bytes);
      return;
    case "chan_close":
      links.get(m.env)?.closeChannel(m.label);
      return;
    case "perf":
      perf ??= [];
      return;
    case "upload": {
      const link = links.get(m.env);
      if (!link) return post({ t: "upload_done", env: m.env, id: m.id, error: "not connected" });
      link.upload(m.req, new Uint8Array(m.data), (r) => {
        if (!r.ok) return post({ t: "upload_done", env: m.env, id: m.id, error: r.reason });
        try {
          post({ t: "upload_done", env: m.env, id: m.id, msg: decodePayload(r.payload) });
        } catch (e) {
          post({ t: "upload_done", env: m.env, id: m.id, error: (e as Error).message });
        }
      });
      return;
    }
  }
};
