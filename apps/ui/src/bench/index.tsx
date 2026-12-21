import { useNavigate, useSearchParams } from "@solidjs/router";
import { onMount } from "solid-js";
import { decodeBridge } from "../protocol/client";
import { threadPath, useEnvironments } from "../shell/context";
import { registerRoute } from "../shell/extensions";
import { SyntheticDaemon, syntheticId } from "./synthetic";

declare global {
  interface Window {
    /** Hooks for Playwright benches (SPEC §13 `bench/ui`). */
    __tandemBench?: { stream(tokensPerSec?: number, durationMs?: number): Promise<void>; items: number };
  }
}

const BENCH_ENV = syntheticId(7);
const BENCH_THREAD = syntheticId(8);

/** `/bench/transcript?items=10000` (`&artifacts=1` adds artifact items): opens a synthetic thread served through the decode worker. */
function BenchTranscript() {
  const [params] = useSearchParams<{ items?: string; artifacts?: string }>();
  const envs = useEnvironments();
  const navigate = useNavigate();
  onMount(() => {
    const items = Math.max(1, Math.min(200_000, Number(params.items) || 10_000));
    const bridge = decodeBridge();
    const daemon = new SyntheticDaemon({ threadId: BENCH_THREAD, items, artifacts: params.artifacts === "1", ingest: (p) => bridge.ingest(BENCH_ENV, p) });
    const env = envs.add({
      id: BENCH_ENV,
      label: "synthetic",
      connector: (events) => {
        bridge.register(BENCH_ENV, events);
        return daemon.connector(events);
      },
    });
    env.connect();
    window.__tandemBench = { stream: (tps, ms) => daemon.startStream(tps, ms), items };
    navigate(threadPath(BENCH_ENV, BENCH_THREAD), { replace: true });
  });
  return <div class="page muted">Preparing synthetic thread…</div>;
}

export function registerBench(): void {
  registerRoute({ path: "/bench/transcript", component: BenchTranscript });
}
