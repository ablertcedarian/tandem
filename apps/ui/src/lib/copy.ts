import { toast } from "../ui";

/** Copies `text`. The phone page is served over plain http, where `navigator.clipboard` does not exist. */
export async function writeClipboard(text: string): Promise<boolean> {
  try {
    if (navigator.clipboard) {
      await navigator.clipboard.writeText(text);
      return true;
    }
  } catch {
    /* refused: the older way may still work */
  }
  const area = document.createElement("textarea");
  area.value = text;
  area.readOnly = true;
  area.style.cssText = "position:fixed;top:0;opacity:0";
  // Inside an open modal dialog the rest of the page cannot take focus.
  (document.querySelector("dialog[open]") ?? document.body).append(area);
  const focused = document.activeElement;
  area.select();
  try {
    return document.execCommand("copy");
  } catch {
    return false;
  } finally {
    area.remove();
    if (focused instanceof HTMLElement) focused.focus({ preventScroll: true });
  }
}

/** Copies `text` and says so. */
export async function copyText(text: string): Promise<void> {
  if (await writeClipboard(text)) toast("Copied", "info", 1500);
  else toast("Could not copy: this browser refused access to the clipboard", "warning");
}
