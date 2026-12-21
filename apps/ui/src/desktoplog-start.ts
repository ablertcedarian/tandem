import { installDesktopLog } from "./state/desktoplog";

// Its own entry, ahead of `main.tsx` in `index.html`: an exception while the app's modules
// evaluate (before `main.tsx` runs a line) still reaches the desktop log. A no-op outside Tauri.
installDesktopLog();
