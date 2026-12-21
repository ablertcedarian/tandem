import temml from "temml";
import "temml/dist/Temml-Local.css";

/**
 * Turns the `language-math` code the markdown renderer emits (`math.ts`) into MathML, in the
 * page, after sanitizing: Temml builds the nodes from the TeX text itself, with `trust` off so
 * commands that add links, images or raw attributes are refused. The TeX stays in
 * an annotation, so copying a formula copies its source. TeX that does not parse stays as code.
 */
const OPTIONS = { throwOnError: true, trust: false, annotate: true, maxSize: [20, 20] as [number, number], maxExpand: 500 };
const MAX_TEX = 4000;

export function renderMath(root: ParentNode): void {
  for (const code of root.querySelectorAll<HTMLElement>("code.language-math, code.language-math-display")) {
    const tex = code.textContent ?? "";
    const inPre = code.parentElement?.tagName === "PRE";
    const display = inPre || code.classList.contains("language-math-display");
    const target = inPre ? code.parentElement! : code;
    if (tex.length > MAX_TEX) continue;
    const host = document.createElement(display ? "div" : "span");
    host.className = display ? "math math-display" : "math";
    try {
      // Temml escapes the TeX's text, and `trust: false` keeps links and attributes out.
      host.innerHTML = temml.renderToString(tex, { ...OPTIONS, displayMode: display });
    } catch (e) {
      code.classList.add("math-error");
      code.title = `Could not render this formula: ${(e as Error).message}`;
      continue;
    }
    target.replaceWith(host);
  }
}
