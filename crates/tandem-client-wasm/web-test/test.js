// Drives the wasm RelaySession against a real tandemd over the route list the device JSON
// names (the relay, or a direct route with no relay): connect (route open, Noise
// IKpsk2, mux), send the Hello and one call the test pre-encoded, and POST every payload that
// arrived (base64) to /result for the test to decode. Parameters come in the query string.
import init, { RelaySession } from "./pkg/tandem_client_wasm.js";

const q = new URLSearchParams(location.search);
const b64 = (s) => Uint8Array.from(atob(s.replace(/-/g, "+").replace(/_/g, "/")), (c) => c.charCodeAt(0));
const enc = (u8) => btoa(String.fromCharCode(...u8));
const report = (o) => fetch("/result", { method: "POST", body: JSON.stringify(o) });

function unpack(buf) {
  const v = new DataView(buf.buffer, buf.byteOffset, buf.byteLength);
  const n = v.getUint32(0, true);
  const out = [];
  let off = 4;
  for (let i = 0; i < n; i++) {
    const len = v.getUint32(off, true);
    off += 4;
    out.push(buf.subarray(off, off + len));
    off += len;
  }
  return out;
}

try {
  await init();
  const key = b64(q.get("key"));
  let stored = null;
  // The WASM `KeyStore`: get/put by key; only the device key is asked for here.
  const store = {
    get: async (k) => (k === "wasm:device_key" ? key : undefined),
    put: async (k, v) => { if (k === "wasm:device_key") stored = v; },
  };
  const session = await RelaySession.fromDevice(JSON.parse(q.get("device")), store);
  const statuses = [];
  session.onStatus((s) => statuses.push(s));
  const payloads = [];
  let gotReply;
  const reply = new Promise((r) => { gotReply = r; });
  let gotWelcome;
  const welcome = new Promise((r) => { gotWelcome = r; });
  session.onBatch((packed) => {
    for (const p of unpack(packed)) {
      payloads.push(enc(p));
      const msg = JSON.parse(new TextDecoder().decode(p.subarray(1)));
      if (msg.id === 7) gotReply();
      if (JSON.stringify(msg).includes("daemon_id")) gotWelcome();
    }
  });
  await session.connect();
  session.send(b64(q.get("hello")));
  await welcome;
  session.send(b64(q.get("call")));
  await reply;
  await report({ ok: true, sas: session.sas(), route: session.route?.() ?? null, statuses, payloads, stored: stored !== null });
  session.close();
} catch (e) {
  await report({ ok: false, error: String(e && e.stack || e) });
}
