import { ensureDaemonBuilt, startReplayDaemon } from "./daemon";

/** One daemon for the whole run; every test makes its own threads, so tests stay independent. */
export default async function globalSetup(): Promise<() => Promise<void>> {
  ensureDaemonBuilt();
  const d = await startReplayDaemon();
  process.env.TANDEM_E2E_URL = d.url;
  process.env.TANDEM_E2E_TOKEN = d.token;
  process.env.TANDEM_E2E_HOME = d.home;
  return () => d.stop();
}
