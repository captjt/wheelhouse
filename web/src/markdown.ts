import DOMPurify from "dompurify";
import { Marked, type Token, type TokenizerAndRendererExtension } from "marked";
import markedFootnote from "marked-footnote";
import { isOwnDocket, ownPrefix } from "./fleet.ts";

/**
 * Markdown as GitHub renders a PR or issue: GFM (tables, task lists,
 * strikethrough, autolinks, footnotes), line breaks where you ended a
 * line, alerts (`> [!NOTE]`), and the HTML people put in PR and issue text
 * (`<details>`, `<summary>`, `<br>`, `<kbd>`, `<sub>`), sanitized. Also:
 * `D-12` links to the docket, and Linear's collapsible sections
 * (`+++ Title` … `+++`) open and close.
 */

/** This hub's own docket ids, as text: `D-12`, or `S-3` on the Studio's hub. */
export function docketRefStart(src: string, prefix: string = ownPrefix()): number | undefined {
  const m = new RegExp(`(^|[^\\w/-])${prefix}-[1-9]\\d{0,8}\\b`).exec(src);
  return m ? m.index + m[1].length : undefined;
}

export function docketRefAt(src: string, prefix: string = ownPrefix()): string | null {
  const m = new RegExp(`^${prefix}-[1-9]\\d{0,8}\\b`).exec(src);
  return m && isOwnDocket(m[0], prefix) ? m[0] : null;
}

const docketRef: TokenizerAndRendererExtension = {
  name: "docket",
  level: "inline",
  start(src) {
    return docketRefStart(src);
  },
  tokenizer(src) {
    const id = docketRefAt(src);
    if (id) return { type: "docket", raw: id, id };
    return undefined;
  },
  renderer(t) {
    return `<a href="#/d/${t.id}">${t.id}</a>`;
  },
};

/**
 * Prose an agent wrapped at a column reads as one paragraph, as it was
 * meant; a line someone ended on purpose keeps its break, as on GitHub.
 * Wrapped lines are 55 to 100 characters, of about one length, and break
 * mid-sentence; a line ended on purpose usually ends a sentence.
 */
export function hardWrapped(raw: string): boolean {
  const lines = raw
    .split("\n")
    .map((l) => l.trim())
    .filter(Boolean);
  if (lines.length < 2) return false;
  const broken = lines.slice(0, -1);
  const lens = broken.map((l) => l.length);
  if (!lens.every((n) => n >= 55 && n <= 100) || Math.max(...lens) - Math.min(...lens) > 30) return false;
  const mid = broken.filter((l) => !/[.!?:;]["')\]*]*$/.test(l)).length;
  return lines.length >= 3 ? mid * 2 >= broken.length : mid === broken.length;
}

/** Soft line breaks (not `  ` or `\` at a line's end) become spaces. */
function unbreak(tokens: Token[]) {
  for (let i = 0; i < tokens.length; i++) {
    const t = tokens[i];
    if (t.type === "br" && t.raw === "\n") tokens[i] = { type: "text", raw: "\n", text: " " } as Token;
    else if ("tokens" in t && Array.isArray(t.tokens)) unbreak(t.tokens);
  }
}

const md = new Marked({ gfm: true, breaks: true, async: false });
md.use(markedFootnote({ description: "Footnotes" }));
md.use({
  extensions: [docketRef],
  walkTokens(token) {
    // A link inside a link's text would nest anchors: keep it as text.
    if (token.type === "link" && token.tokens) {
      token.tokens = token.tokens.map((t) => (t.type === "docket" ? ({ type: "text", raw: t.raw, text: t.raw } as Token) : t));
    }
    if ((token.type === "paragraph" || (token.type === "text" && "tokens" in token && token.tokens)) && hardWrapped(token.raw)) {
      unbreak((token as { tokens: Token[] }).tokens);
    }
  },
});

/** Linear's `+++ Title` … `+++` collapsibles, outside code blocks. */
function linearCollapsibles(text: string): string {
  if (!text.includes("+++")) return text;
  const out: string[] = [];
  let fence: string | null = null;
  let open = 0;
  for (const line of text.split("\n")) {
    const f = /^\s*(```+|~~~+)/.exec(line);
    if (f) fence = fence ? (line.trim().startsWith(fence) ? null : fence) : f[1];
    if (!fence) {
      const start = /^\+\+\+\s+(\S.*)$/.exec(line);
      if (start) {
        out.push(`<details><summary>${escape(start[1].trim())}</summary>`, "");
        open++;
        continue;
      }
      if (/^\+\+\+\s*$/.test(line) && open > 0) {
        out.push("", "</details>", "");
        open--;
        continue;
      }
    }
    out.push(line);
  }
  while (open-- > 0) out.push("", "</details>");
  return out.join("\n");
}

function escape(s: string) {
  return s.replace(/&/g, "&amp;").replace(/</g, "&lt;").replace(/>/g, "&gt;");
}

let hooked = false;

/**
 * Sanitized, as DOM nodes: never serialized and parsed again, so nothing
 * the sanitizer cleared can come back through a second parse (mXSS).
 */
function purify(html: string, forbid: string[] = []): DocumentFragment {
  if (!hooked) {
    hooked = true;
    DOMPurify.addHook("afterSanitizeAttributes", (node) => {
      if (node.tagName === "A") {
        const href = node.getAttribute("href") || "";
        if (href && !href.startsWith("#")) {
          node.setAttribute("target", "_blank");
          node.setAttribute("rel", "noreferrer noopener");
        }
      }
      if (node.tagName === "IMG") node.setAttribute("loading", "lazy");
      if (node.tagName === "INPUT") node.setAttribute("disabled", "");
    });
  }
  return DOMPurify.sanitize(html, {
    ADD_ATTR: ["target"],
    FORBID_TAGS: ["style", "form", "button", "textarea", "select", "option", "iframe", "video", "audio", "source", ...forbid],
    FORBID_ATTR: ["style", "class"],
    // Ids (footnotes) get a `user-content-` prefix, as on GitHub, so text
    // can't clobber the page's own names.
    SANITIZE_NAMED_PROPS: true,
    RETURN_DOM_FRAGMENT: true,
  });
}

const ALERTS: Record<string, string> = { NOTE: "Note", TIP: "Tip", IMPORTANT: "Important", WARNING: "Warning", CAUTION: "Caution" };

/**
 * What the app adds to sanitized nodes, on the nodes: a scroller around
 * each table, a class on each docket link, and GitHub's alerts (a quote
 * whose first line is `[!NOTE]`, `[!TIP]`, …).
 */
function finish(root: DocumentFragment): DocumentFragment {
  root.querySelectorAll("table").forEach((t) => {
    const wrap = document.createElement("div");
    wrap.className = "prose-table";
    t.replaceWith(wrap);
    wrap.appendChild(t);
  });
  root.querySelectorAll<HTMLAnchorElement>("a[href]").forEach((a) => {
    const href = a.getAttribute("href") || "";
    if (href.startsWith("#/d/") && isOwnDocket(href.slice(4))) a.classList.add("docket-ref");
  });
  root.querySelectorAll("blockquote").forEach((q) => {
    const p = q.firstElementChild;
    const first = p?.tagName === "P" ? p.firstChild : null;
    if (!p || !first || first.nodeType !== Node.TEXT_NODE) return;
    const m = /^\s*\[!(NOTE|TIP|IMPORTANT|WARNING|CAUTION)\]\s*/.exec(first.textContent || "");
    if (!m) return;
    q.setAttribute("data-alert", m[1].toLowerCase());
    first.textContent = (first.textContent || "").slice(m[0].length);
    if (!first.textContent) first.remove();
    if (p.firstChild?.nodeName === "BR") p.firstChild.remove();
    const title = document.createElement("p");
    title.setAttribute("data-alert-title", "");
    title.textContent = ALERTS[m[1]];
    q.insertBefore(title, p);
    if (!p.textContent?.trim() && !p.children.length) p.remove();
  });
  return root;
}

// Rendered Markdown, by its text, the most recently used kept: enough for
// a long docket's entries and its chat both, so reopening one or a refetch
// renders nothing again.
const cache = new Map<string, DocumentFragment>();
const KEPT = 1500;
const LIMIT = 400_000;

/** A cached rendering, now the most recently used. */
function hit<K, V>(m: Map<K, V>, k: K): V | undefined {
  const v = m.get(k);
  if (v !== undefined) {
    m.delete(k);
    m.set(k, v);
  }
  return v;
}

function pre(text: string): DocumentFragment {
  const f = document.createDocumentFragment();
  const el = document.createElement("pre");
  el.textContent = text;
  f.appendChild(el);
  return f;
}

/**
 * Markdown as sanitized nodes, cached by the text and this hub's prefix
 * (its own dockets are links, and it's known once the state arrives).
 * Callers insert a clone
 * (`.cloneNode(true)`), never the cached fragment itself.
 */
export function renderMarkdown(text: string, opts: { images?: boolean } = {}): DocumentFragment {
  const images = opts.images !== false;
  const key = `${ownPrefix()}\u0000${images ? "" : "noimg"}\u0000${text}`;
  const was = hit(cache, key);
  if (was) return was;
  let frag: DocumentFragment;
  if (text.length > LIMIT) {
    frag = pre(`${text.slice(0, LIMIT)}\n…`);
  } else {
    let html: string | null;
    try {
      html = md.parse(linearCollapsibles(text.replace(/\r\n?/g, "\n"))) as string;
    } catch {
      html = null;
    }
    frag = html === null ? pre(text) : finish(purify(html, images ? [] : ["img", "picture"]));
  }
  if (cache.size >= KEPT) cache.delete(cache.keys().next().value as string);
  cache.set(key, frag);
  return frag;
}

const inlineCache = new Map<string, DocumentFragment>();

/**
 * One line of Markdown, inline only (`code`, **bold**, _em_, ~~del~~,
 * links), for summaries and list rows. A leading heading mark or bullet is
 * dropped. With `links: false` (inside a row that's a link itself), links
 * keep their text but aren't links.
 */
export function renderInline(text: string, links = true): DocumentFragment {
  const k = `${ownPrefix()}\u0000${links ? 1 : 0}${text}`;
  const was = hit(inlineCache, k);
  if (was) return was;
  const line = text.slice(0, 4000).replace(/\s*\n\s*/g, " ").replace(/^\s*(#{1,6}\s+|[-*+]\s+|>\s*)/, "");
  let frag: DocumentFragment;
  try {
    frag = purify(md.parseInline(line) as string, links ? [] : ["a"]);
  } catch {
    frag = document.createDocumentFragment();
    frag.appendChild(document.createTextNode(line));
  }
  if (inlineCache.size >= KEPT) inlineCache.delete(inlineCache.keys().next().value as string);
  inlineCache.set(k, frag);
  return frag;
}

// ---- task lists ----

const TASK = /^((?:\s*>)*\s*(?:[-*+]|\d+[.)])\s+)\[( |x|X)\](?=\s|$)/;

/** Where each task box is in the text: its line, outside code blocks. */
function taskLines(lines: string[]): number[] {
  const out: number[] = [];
  let fence: string | null = null;
  lines.forEach((line, i) => {
    const f = /^\s*(```+|~~~+)/.exec(line);
    if (f) {
      fence = fence ? (line.trim().startsWith(fence) ? null : fence) : f[1];
      return;
    }
    if (!fence && TASK.test(line)) out.push(i);
  });
  return out;
}

/**
 * The text with its `index`th task box ticked or cleared, or null when the
 * boxes in the text don't match the `count` rendered (then it's safer to
 * edit by hand).
 */
export function toggleTask(text: string, index: number, checked: boolean, count: number): string | null {
  const lines = text.split("\n");
  const at = taskLines(lines);
  if (at.length !== count || index < 0 || index >= at.length) return null;
  const n = at[index];
  lines[n] = lines[n].replace(TASK, (_m, pre: string) => `${pre}[${checked ? "x" : " "}]`);
  return lines.join("\n");
}
