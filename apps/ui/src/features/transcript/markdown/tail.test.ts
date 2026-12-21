// @vitest-environment jsdom
import { describe, expect, it } from "vitest";
import { placeTail, streamedSuffix, tailHost } from "./tail";

function root(html: string): HTMLElement {
  const el = document.createElement("div");
  el.innerHTML = html;
  return el;
}

describe("streamed tail", () => {
  it("is the text past the rendered prefix, or nothing when the text was cut back", () => {
    expect(streamedSuffix("hello", "hello wor")).toBe(" wor");
    expect(streamedSuffix("hello", "hello")).toBe("");
    expect(streamedSuffix("hello world", "hello")).toBe("");
    expect(streamedSuffix("abc", "abd and more")).toBe("");
  });

  it("goes into the innermost last element of the last block", () => {
    expect(tailHost(root(`<div class="md-block"><p>one</p>\n</div>`), null).tagName).toBe("P");
    expect(tailHost(root(`<div class="md-block"><ul><li>a</li><li>b</li></ul>\n</div>`), null).textContent).toBe("b");
    expect(tailHost(root(`<div class="md-block"><pre><code>x</code></pre></div>`), null).tagName).toBe("CODE");
    // Text after the last element: append after it, not inside the element.
    expect(tailHost(root(`<div class="md-block"><p>a <em>b</em> c</p></div>`), null).tagName).toBe("P");
    expect(tailHost(root(`<div class="md-block"><p>a<br></p></div>`), null).tagName).toBe("P");
    expect(tailHost(root(""), null).tagName).toBe("DIV");
    // Never inside inline elements or headings.
    expect(tailHost(root(`<div class="md-block"><p>use <code>foo</code></p></div>`), null).tagName).toBe("P");
    expect(tailHost(root(`<div class="md-block"><p>see <a href="x">link</a></p></div>`), null).tagName).toBe("P");
    expect(tailHost(root(`<div class="md-block"><p><strong>bold</strong></p></div>`), null).tagName).toBe("P");
    expect(tailHost(root(`<div class="md-block"><h1>Title</h1></div>`), null).className).toBe("md-block");
  });

  it("continues the line outside closed inline elements", () => {
    const code = root(`<div class="md-block"><p>use <code>foo</code></p></div>`);
    placeTail(code, null, " and then", "use `foo`");
    expect(code.querySelector("code")!.textContent).toBe("foo");
    expect(code.querySelector("p")!.textContent).toBe("use foo and then");
    const link = root(`<div class="md-block"><p>see <a href="x">link</a></p></div>`);
    placeTail(link, null, " more", "see [link](x)");
    expect(link.querySelector("a")!.textContent).toBe("link");
    expect(link.querySelector("p")!.textContent).toBe("see link more");
  });

  it("shows a suffix that starts a new block as its own plain block after the last one", () => {
    const h = root(`<div class="md-block"><h1>Title</h1></div>`);
    let tail = placeTail(h, null, "\nFirst para", "# Title\n");
    expect(h.querySelector("h1")!.textContent).toBe("Title");
    expect(h.querySelector(".md-tail")!.textContent).toBe("First para");
    tail = placeTail(h, tail, "\nFirst paragraph", "# Title\n");
    expect(h.querySelectorAll(".md-tail")).toHaveLength(1);
    expect(h.querySelector(".md-tail")!.textContent).toBe("First paragraph");
    expect(placeTail(h, tail, "", "# Title\n")).toBeNull();
    expect(h.querySelector(".md-tail")).toBeNull();

    const p = root(`<div class="md-block"><p>one</p></div>`);
    placeTail(p, null, "\n\ntwo", "one");
    expect(p.querySelector("p")!.textContent).toBe("one");
    expect(p.querySelector(".md-tail")!.textContent).toBe("two");
    const after = root(`<div class="md-block"><p>one</p></div>`);
    placeTail(after, null, "two", "one\n\n");
    expect(after.querySelector(".md-tail")!.textContent).toBe("two");
    // A single newline is a soft break: same paragraph.
    const soft = root(`<div class="md-block"><p>one</p></div>`);
    placeTail(soft, null, "\ntwo", "one");
    expect(soft.querySelector(".md-tail")).toBeNull();
    expect(soft.querySelector("p")!.textContent).toBe("one\ntwo");
  });

  it("keeps blank lines inside an open code fence and leaves a closed one", () => {
    const open = root(`<div class="md-block"><pre><code>x</code></pre></div>`);
    placeTail(open, null, "\n\ny", "```\nx");
    expect(open.querySelector("code")!.textContent).toBe("x\n\ny");
    const closed = root(`<div class="md-block"><pre><code>x</code></pre></div>`);
    placeTail(closed, null, "after", "```\nx\n```\n");
    expect(closed.querySelector("code")!.textContent).toBe("x");
    expect(closed.querySelector(".md-tail")!.textContent).toBe("after");
  });

  it("appends in place while the suffix grows and moves when the blocks are replaced", () => {
    const r = root(`<div class="md-block"><p>hello</p></div>`);
    let tail = placeTail(r, null, " wo");
    expect(r.textContent).toBe("hello wo");
    const same = placeTail(r, tail, " world");
    expect(same).toBe(tail);
    expect(r.textContent).toBe("hello world");
    // The worker caught up: the tail block was re-rendered, the suffix is shorter now.
    r.innerHTML = `<div class="md-block"><p>hello world</p></div>`;
    tail = placeTail(r, same, "!");
    expect(r.querySelector("p")!.textContent).toBe("hello world!");
    expect(placeTail(r, tail, "")).toBeNull();
    expect(r.textContent).toBe("hello world");
  });
});
