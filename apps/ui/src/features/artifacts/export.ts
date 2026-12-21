import { createIsolatedFrame } from "../../lib/isolation/frame";
import { isTauri, tauriApi } from "../../protocol/tauri";
import { nativePhone } from "../../shell/layout";
import { toast } from "../../ui";
import type { ArtifactType } from "./model";

/**
 * Copy, download and open-in-browser for an artifact's content, per shell:
 * - desktop: `artifact_export` (Rust) saves into ~/Downloads or opens the file in the default
 *   browser, outside the app;
 * - phone app: the share sheet (a WKWebView has no downloads);
 * - browser: a download, and a new tab that runs the page inside the same sandboxed frame host
 *   the pane uses (never as the app's own origin).
 */

const desktop = (): boolean => isTauri() && !nativePhone();

export async function copyArtifact(content: string): Promise<void> {
  try {
    await navigator.clipboard.writeText(content);
    toast("Copied");
  } catch (e) {
    toast(`Could not copy: ${(e as Error).message}`, "warning");
  }
}

function blobDownload(name: string, content: string, mime: string): void {
  // A download, not a navigation: the blob never renders as a document of the app's origin.
  const url = URL.createObjectURL(new Blob([content], { type: `${mime};charset=utf-8` }));
  const a = document.createElement("a");
  a.href = url;
  a.download = name;
  a.rel = "noopener";
  document.body.appendChild(a);
  a.click();
  a.remove();
  setTimeout(() => URL.revokeObjectURL(url), 30_000);
}

/** The label the download action gets in this shell. */
export function downloadLabel(): string {
  return nativePhone() ? "Share" : "Download";
}

export async function downloadArtifact(name: string, content: string, mime: string): Promise<void> {
  try {
    if (desktop()) {
      const api = await tauriApi();
      const path = await api.invoke<string>("artifact_export", { name, content, action: "save" });
      toast(`Saved to ${path.replace(/^\/Users\/[^/]+/, "~")}`, "success");
      return;
    }
    if (nativePhone()) {
      const file = new File([content], name, { type: mime });
      if (navigator.canShare?.({ files: [file] })) {
        await navigator.share({ files: [file], title: name });
        return;
      }
      await navigator.clipboard.writeText(content);
      toast("Sharing files is not available here; copied the content instead");
      return;
    }
    blobDownload(name, content, mime);
  } catch (e) {
    if ((e as Error).name === "AbortError") return;
    toast(`${downloadLabel()}: ${(e as Error).message}`, "warning");
  }
}

/** Whether "Open in browser" is offered: not in the phone app, and only for pages and images. */
export function canOpenInBrowser(type: ArtifactType): boolean {
  return !nativePhone() && (type === "html" || type === "svg");
}

export async function openArtifactInBrowser(name: string, content: string, type: ArtifactType): Promise<void> {
  try {
    if (desktop()) {
      const api = await tauriApi();
      await api.invoke<string>("artifact_export", { name, content, action: "open" });
      return;
    }
    // An empty tab of the app's origin that holds nothing but the sandboxed frame; the page runs
    // in the frame's opaque origin, exactly as in the pane.
    const w = window.open("", "_blank");
    if (!w) {
      toast("The browser blocked the new tab", "warning");
      return;
    }
    const doc = w.document;
    doc.title = name;
    const style = doc.createElement("style");
    style.textContent = "html,body{margin:0;height:100%;background:#fff}iframe{display:block;border:0;width:100%;height:100%}";
    doc.head.appendChild(style);
    const frame = createIsolatedFrame(content, { scripts: type === "html" }, name, w);
    doc.body.appendChild(doc.adoptNode(frame));
    w.focus();
  } catch (e) {
    toast(`Could not open: ${(e as Error).message}`, "warning");
  }
}
