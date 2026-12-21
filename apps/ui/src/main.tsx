import { render } from "solid-js/web";
import { registerBench } from "./bench";
import { registerFeatures } from "./features";
import { App } from "./shell/App";
import { applyTheme } from "./shell/theme";
import { connectSavedEnvironments } from "./shell/startup";
import { isTauri } from "./protocol/tauri";
import { registerJoinCard } from "./features/join";
import { ensureWasmTransport, wasmNeededAtStartup, wasmShipped } from "./features/join/wasm";
import "./styles/theme.css";
import "./styles/app.css";

applyTheme();
registerFeatures();
registerBench();
connectSavedEnvironments();

render(() => <App />, document.getElementById("root")!);

// Browser builds that ship the WASM transport reach remote daemons (direct routes or the relay)
// like the native shells. It is compiled only when needed (saved remote environments, a join
// link, or the Join page), after the first render, so other pages pay nothing for it.
if (!isTauri()) {
  if (wasmNeededAtStartup()) void ensureWasmTransport().then((ok) => ok && registerJoinCard(true));
  else void wasmShipped().then((ok) => ok && registerJoinCard(true));
}
