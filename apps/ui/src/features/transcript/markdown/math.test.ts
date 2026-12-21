// @vitest-environment jsdom
import { describe, expect, it } from "vitest";
import { renderMarkdown } from "./render";
import { renderMath } from "./render-math";

const CHAIN = String.raw`$$\text{Tok/s}_{\text{eff}} = \text{HW Roofline} \times \underbrace{\eta_{\text{kernel}}}_{\text{GEMM/Attn/MoE}} \times \underbrace{\eta_{\text{batch}}}_{\text{KV packing / prefix}}$$`;

describe("math in markdown", () => {
  it("keeps TeX verbatim instead of reading underscores as emphasis", () => {
    const html = renderMarkdown(`You can factor it:\n\n${CHAIN}\n\nWhere the roofline…`);
    expect(html).toContain('<pre><code class="language-math">');
    expect(html).toContain(String.raw`\text{Tok/s}_{\text{eff}}`);
    expect(html).toContain(String.raw`\underbrace{\eta_{\text{kernel}}}_{\text{GEMM/Attn/MoE}}`);
    expect(html).not.toContain("<em>");
  });

  it("handles inline forms and leaves prices alone", () => {
    expect(renderMarkdown(String.raw`speed $\eta_{a} \times \eta_{b}$ here`)).toContain(String.raw`<code class="language-math">\eta_{a} \times \eta_{b}</code>`);
    expect(renderMarkdown(String.raw`also \(x_1 + x_2\) works`)).toContain('<code class="language-math">x_1 + x_2</code>');
    expect(renderMarkdown(String.raw`see $$a_b$$ inline`)).toContain('<code class="language-math-display">a_b</code>');
    expect(renderMarkdown("costs $5 and $10 today")).not.toContain("language-math");
    expect(renderMarkdown("a $ b $ c")).not.toContain("language-math");
    expect(renderMarkdown(String.raw`not math \$x\$`)).not.toContain("language-math");
    expect(renderMarkdown("`$x$` stays code")).toContain("<code>$x$</code>");
  });

  it("takes \\[ … \\] blocks over several lines and escapes their text", () => {
    const html = renderMarkdown("\\[\na < b\n\\]");
    expect(html).toContain('<pre><code class="language-math">a &lt; b</code></pre>');
  });

  it("renders to MathML in the page, keeping the TeX for copying", () => {
    const el = document.createElement("div");
    el.innerHTML = renderMarkdown(`${CHAIN}\n\nand $x^2$ inline`);
    renderMath(el);
    expect(el.querySelectorAll("math").length).toBe(2);
    expect(el.querySelector(".math-display math")?.getAttribute("display")).toBe("block");
    expect(el.querySelector('annotation[encoding="application/x-tex"]')?.textContent).toContain("Tok/s");
    expect(el.querySelector("code.language-math")).toBeNull();
  });

  it("leaves TeX it cannot parse as code, and refuses links", () => {
    const el = document.createElement("div");
    el.innerHTML = renderMarkdown(String.raw`$\frac{1}{$ and $\href{javascript:alert(1)}{x}$`);
    renderMath(el);
    expect(el.querySelector("a, [href]")).toBeNull();
    expect(el.querySelectorAll("code.math-error").length).toBeGreaterThan(0);
  });
});
