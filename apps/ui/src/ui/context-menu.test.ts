// @vitest-environment jsdom
import { afterEach, describe, expect, it } from "vitest";
import { installContextMenuGuard, wantsNativeContextMenu } from "./index";

const fire = (el: Element, init: MouseEventInit = {}) => {
  const e = new MouseEvent("contextmenu", { bubbles: true, cancelable: true, ...init });
  el.dispatchEvent(e);
  return e.defaultPrevented;
};

describe("context menu guard", () => {
  afterEach(() => {
    document.body.innerHTML = "";
    window.getSelection()?.removeAllRanges();
  });

  it("keeps the browser menu for text fields and selected text only", () => {
    document.body.innerHTML = `<div id="row">Row</div><input id="f" /><textarea id="t"></textarea><div contenteditable="true" id="c"></div>`;
    expect(wantsNativeContextMenu(document.getElementById("row"))).toBe(false);
    for (const id of ["f", "t", "c"]) expect(wantsNativeContextMenu(document.getElementById(id))).toBe(true);
    const range = document.createRange();
    range.selectNodeContents(document.getElementById("row")!);
    window.getSelection()!.addRange(range);
    expect(wantsNativeContextMenu(document.getElementById("row"))).toBe(true);
  });

  it("suppresses the webview menu elsewhere, unless Shift is held", () => {
    document.body.innerHTML = `<div id="row">Row</div><input id="f" />`;
    const off = installContextMenuGuard();
    expect(fire(document.getElementById("row")!)).toBe(true);
    expect(fire(document.getElementById("f")!)).toBe(false);
    expect(fire(document.getElementById("row")!, { shiftKey: true })).toBe(false);
    off();
    expect(fire(document.getElementById("row")!)).toBe(false);
  });
});
