/// <reference lib="webworker" />
import { BlockRenderer } from "./render";
import type { MdReply, MdRequest } from "./protocol";

declare const self: DedicatedWorkerGlobalScope;

const renderer = new BlockRenderer();

self.onmessage = (ev: MessageEvent<MdRequest>) => {
  const { id, key, text } = ev.data;
  let reply: MdReply;
  try {
    reply = { id, key, blocks: renderer.render(text) };
  } catch (e) {
    reply = { id, key, blocks: [], error: (e as Error).message };
  }
  self.postMessage(reply);
};
