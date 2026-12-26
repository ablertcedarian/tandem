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

// Browser builds that ship the WASM transport reach remote daemons (direct routes or the relay)
// like the native shells. With a saved remote environment (or a join link) it starts loading
// before the first render: the render does not wait for it, and it already shows the saved
// thread list. Other pages only check that it is there and pay nothing for it.
if (!isTauri()) {
  if (wasmNeededAtStartup()) void ensureWasmTransport().then((ok) => ok && registerJoinCard(true));
  else void wasmShipped().then((ok) => ok && registerJoinCard(true));
}

render(() => <App />, document.getElementById("root")!);
