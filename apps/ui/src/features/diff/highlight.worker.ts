/// <reference lib="webworker" />
import hljs from "highlight.js/lib/core";
import bash from "highlight.js/lib/languages/bash";
import c from "highlight.js/lib/languages/c";
import cpp from "highlight.js/lib/languages/cpp";
import csharp from "highlight.js/lib/languages/csharp";
import css from "highlight.js/lib/languages/css";
import dockerfile from "highlight.js/lib/languages/dockerfile";
import go from "highlight.js/lib/languages/go";
import ini from "highlight.js/lib/languages/ini";
import java from "highlight.js/lib/languages/java";
import javascript from "highlight.js/lib/languages/javascript";
import json from "highlight.js/lib/languages/json";
import kotlin from "highlight.js/lib/languages/kotlin";
import lua from "highlight.js/lib/languages/lua";
import makefile from "highlight.js/lib/languages/makefile";
import markdown from "highlight.js/lib/languages/markdown";
import php from "highlight.js/lib/languages/php";
import python from "highlight.js/lib/languages/python";
import ruby from "highlight.js/lib/languages/ruby";
import rust from "highlight.js/lib/languages/rust";
import scss from "highlight.js/lib/languages/scss";
import sql from "highlight.js/lib/languages/sql";
import swift from "highlight.js/lib/languages/swift";
import typescript from "highlight.js/lib/languages/typescript";
import xml from "highlight.js/lib/languages/xml";
import yaml from "highlight.js/lib/languages/yaml";
import { escapeHtml, splitHighlightedLines } from "./split-lines";
import type { HighlightRequest, HighlightResponse } from "./highlight";

/** Syntax highlighting off the UI thread (SPEC §12). */

declare const self: DedicatedWorkerGlobalScope;

const langs = { bash, c, cpp, csharp, css, dockerfile, go, ini, java, javascript, json, kotlin, lua, makefile, markdown, php, python, ruby, rust, scss, sql, swift, typescript, xml, yaml };
for (const [name, def] of Object.entries(langs)) hljs.registerLanguage(name, def);

/** Beyond this a side is shown plain: highlighting megabytes would stall the worker queue. */
const MAX_CHARS = 256 * 1024;

function highlight(req: HighlightRequest): string[] {
  const text = req.lines.join("\n");
  if (req.lang && hljs.getLanguage(req.lang) && text.length <= MAX_CHARS) {
    try {
      const out = splitHighlightedLines(hljs.highlight(text, { language: req.lang, ignoreIllegals: true }).value);
      if (out.length === req.lines.length) return out;
    } catch {
      // fall through to plain text
    }
  }
  return req.lines.map(escapeHtml);
}

self.onmessage = (ev: MessageEvent<HighlightRequest>) => {
  const req = ev.data;
  self.postMessage({ id: req.id, html: highlight(req) } satisfies HighlightResponse);
};
