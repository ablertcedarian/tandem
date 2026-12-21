import { expect, test } from "@playwright/test";
import { type Daemon, FIXTURES, RpcClient, startDaemon } from "./daemon";
import { newThread } from "./m3/support";

/**
 * The thread's account picker fed by M2's `account.list` (M3 deferred this step to the m2
 * merge). Its own daemon, so the extra account never shows up in the shared daemon's flows.
 */

test.describe.configure({ mode: "serial" });

let daemon: Daemon;
let rpc: RpcClient;
let work: string;

test.beforeAll(async () => {
  daemon = await startDaemon(["--fixture", FIXTURES[3]!]);
  rpc = new RpcClient(daemon);
  const added = await rpc.call({
    type: "account.add",
    // ACP agents run on their own login (M2 refuses extra ACP accounts), so a Claude account.
    harness: { kind: "claude" },
    label: "Work",
    kind: "api_key",
  });
  if (added.type !== "account") throw new Error(`account.add answered ${added.type}`);
  work = added.account.account_id;
});

test.afterAll(async () => {
  rpc?.close();
  await daemon?.stop();
});

test("account picker lists account.list rows and sets the thread's account", async ({ page }) => {
  await page.goto(daemon.uiPath("/"));
  await expect(page.getByTestId("env-state").first()).toContainText("connected", { timeout: 15_000 });
  const threadId = await newThread(page);
  // The e2e daemon runs without real drivers; the selection still names Claude, whose
  // accounts the picker then offers.
  await rpc.call({ type: "selection.harness", thread_id: threadId, harness: { kind: "claude" } });
  const bar = page.getByRole("toolbar", { name: "Thread selection" });
  const account = bar.getByLabel("Account");
  await expect(account.locator("option")).toHaveText(["Default account", "Work"]);
  await account.selectOption(work);
  await expect
    .poll(async () => {
      const got = await rpc.call({ type: "thread.list" });
      return got.type === "thread_page" ? got.threads.find((t) => t.thread_id === threadId)?.selection.account_id : null;
    })
    .toBe(work);
  // The choice survives a reload (it is the thread's selection, not page state).
  await page.reload();
  await expect(page.getByRole("toolbar", { name: "Thread selection" }).getByLabel("Account")).toHaveValue(work);
});
