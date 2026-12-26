import * as accounts from "./accounts";
import * as approvals from "./approvals";
import * as artifacts from "./artifacts";
import * as audit from "./audit";
import * as composer from "./composer";
import * as desktop from "./desktop";
import * as devices from "./devices";
import * as diagnostics from "./diagnostics";
import * as diff from "./diff";
import * as fork from "./fork";
import * as files from "./files";
import * as join from "./join";
import * as mcp from "./mcp";
import * as network from "./network";
import * as notifications from "./notifications";
import * as onboarding from "./onboarding";
import * as pr from "./pr";
import * as push from "./push";
import * as palette from "./palette";
import * as recap from "./recap";
import * as selection from "./selection";
import * as settings from "./settings";
import * as share from "./share";
import * as ssh from "./ssh";
import * as start from "./start";
import * as terminal from "./terminal";
import * as threads from "./threads";
import * as transcript from "./transcript";
import { nativePhone } from "../shell/layout";

/** Every feature registers its panels, settings pages and routes through the shell. */
export function registerFeatures(): void {
  for (const f of [
    threads,
    start,
    transcript,
    composer,
    fork,
    approvals,
    recap,
    selection,
    accounts,
    mcp,
    diff,
    pr,
    files,
    artifacts,
    terminal,
    share,
    devices,
    network,
    audit,
    settings,
    onboarding,
    palette,
    notifications,
    diagnostics,
    // The phone app has no ssh, askpass, LaunchAgent, dock or power assertion (M5 clients).
    ...(nativePhone() ? [] : [ssh, desktop]),
    join,
    push,
  ]) {
    f.register();
  }
}
