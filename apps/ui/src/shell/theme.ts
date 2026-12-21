import { createSignal } from "solid-js";

export type ThemePref = "system" | "light" | "dark";

const KEY = "tandem.theme";

function load(): ThemePref {
  try {
    const v = localStorage.getItem(KEY);
    return v === "light" || v === "dark" ? v : "system";
  } catch {
    return "system";
  }
}

const [theme, setThemeSignal] = createSignal<ThemePref>(load());

/** Device setting; `system` follows `prefers-color-scheme` through CSS alone. */
export function applyTheme(pref: ThemePref = theme()): void {
  const root = document.documentElement;
  if (pref === "system") delete root.dataset.theme;
  else root.dataset.theme = pref;
}

export function setTheme(pref: ThemePref): void {
  setThemeSignal(pref);
  try {
    localStorage.setItem(KEY, pref);
  } catch {
    // storage blocked: the choice lasts for this session
  }
  applyTheme(pref);
}

export { theme };
