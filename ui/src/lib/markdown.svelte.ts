import DOMPurify from "dompurify";
import { Marked, type Renderer, type TokenizerAndRendererExtension, type Tokens } from "marked";
import { Theme, themeManager } from "@immich/ui";
import type { HLJSApi } from "highlight.js";
import type katexModule from "katex";
import { inlineImage } from "./images.ts";
import mermaidFrameUrl from "./mermaid-frame.ts?worker&url";
import { bareId, leadingId, workHref, workRefId, workTitle } from "./work-refs.svelte.ts";

// Everything rendered here is hostile: an agent's words follow what it read, and a user pastes pages. Markdown is all
// that's meant to render, so raw HTML shows as the text it was written as, and what the sanitizer lets through is only
// what markdown produces, plus what the highlighter and KaTeX make of code and maths.

const escapes: Record<string, string> = {
  "&": "&amp;",
  "<": "&lt;",
  ">": "&gt;",
  '"': "&quot;",
  "'": "&#39;",
};
const escape = (text: string) => text.replace(/[&<>"']/g, (c) => escapes[c]);

function link(href: string, text: string): string {
  return `<a href="${escape(href)}">${escape(text)}</a>`;
}

// The highlighter, KaTeX and Mermaid load on first use, each a chunk of its own; until one has, what it would render
// shows as plain text. Rendering reads `loaded.version`, so a component that rendered before re-renders when it lands.
const loaded = $state({ version: 0 });
let hljs: HLJSApi | null = null;
let katex: typeof katexModule | null = null;
const loading = new Set<string>();

function load(name: string, importer: () => Promise<void>) {
  if (loading.has(name)) return;
  loading.add(name);
  // A chunk that fails to load (e.g. the runtime was redeployed meanwhile) leaves the text plain.
  importer().then(
    () => loaded.version++,
    () => {},
  );
}

const needHighlighter = () =>
  load("hljs", async () => {
    hljs = (await import("highlight.js/lib/common")).default;
  });
const needKatex = () =>
  load("katex", async () => {
    const [module] = await Promise.all([import("katex"), import("katex/dist/katex.min.css")]);
    katex = module.default;
  });

/** Diagrams by theme and source: the image, or null for one Mermaid couldn't render. */
const diagrams = new Map<string, string | null>();
let diagramQueue = Promise.resolve();
/** Whether the Markdown being parsed now draws its diagrams: not while a message streams in. */
let drawDiagrams = false;

function diagram(source: string): string | null | undefined {
  const dark = themeManager.value === Theme.Dark;
  const key = `${dark ? "dark" : "light"}\n${source}`;
  if (!diagrams.has(key) && !loading.has(key)) {
    loading.add(key);
    // Mermaid keeps global state, so diagrams render one at a time.
    diagramQueue = diagramQueue.then(async () => {
      diagrams.set(key, await renderDiagram(source, dark).catch(() => null));
      loading.delete(key);
      loaded.version++;
    });
  }
  return diagrams.get(key);
}

/** Mermaid's renderer, in a frame of its own (`mermaid-frame.ts`), loaded with the first diagram. */
let frame: Promise<NonNullable<Window["renderMermaid"]>> | null = null;

function mermaidFrame() {
  frame ??= new Promise((resolve, reject) => {
    const iframe = document.createElement("iframe");
    iframe.setAttribute("aria-hidden", "true");
    iframe.tabIndex = -1;
    // Laid out, as Mermaid measures text, but out of sight.
    iframe.style.cssText = "position:fixed;left:-10000px;top:0;width:1600px;height:1200px;border:0;visibility:hidden";
    // Its own policy narrows the page's: the frame's script and its chunks, and no other request.
    iframe.srcdoc =
      `<!doctype html><meta http-equiv="Content-Security-Policy" content="default-src 'none'; script-src 'self'; ` +
      `style-src 'unsafe-inline'; img-src data:"><script type="module" src="${escape(mermaidFrameUrl)}"></script>`;
    iframe.addEventListener("load", () => {
      const render = iframe.contentWindow?.renderMermaid;
      if (render) resolve(render);
      else reject(new Error("Mermaid's frame didn't load"));
    });
    document.body.append(iframe);
  });
  return frame;
}

async function renderDiagram(source: string, dark: boolean): Promise<string> {
  const render = await mermaidFrame();
  return svgImage(await render(source, dark));
}

const svgPurify = DOMPurify(window);
svgPurify.addHook("afterSanitizeAttributes", (node) => {
  for (const name of ["href", "xlink:href"]) {
    const href = node.getAttribute(name);
    if (href !== null && !/^https?:/i.test(href)) node.removeAttribute(name);
  }
});

/**
 * Mermaid's SVG, sanitized again and made an image: a `data:` image can't run script, load anything or style the page
 * around it, whatever got past Mermaid and the sanitizer.
 */
function svgImage(svg: string): string {
  const body = svgPurify.sanitize(svg, {
    USE_PROFILES: { svg: true, svgFilters: true },
    FORBID_TAGS: ["foreignObject", "script"],
    RETURN_DOM: true,
  }) as HTMLElement;
  const root = body.querySelector("svg");
  if (!root) throw new Error("no diagram");
  // Sized as drawn, so the image keeps its size and scales down to fit.
  const [, , width, height] = (root.getAttribute("viewBox") ?? "").split(/[\s,]+/).map(Number);
  if (width > 0 && height > 0) {
    root.setAttribute("width", String(width));
    root.setAttribute("height", String(height));
    root.style.removeProperty("max-width");
  }
  return `data:image/svg+xml;charset=utf-8,${encodeURIComponent(new XMLSerializer().serializeToString(root))}`;
}

// Wrapped so `Markdown.svelte` can give the block a copy button that stays put while the code scrolls sideways.
const codeBlock = (pre: string) => `<div class="code-block">${pre}</div>`;

function code({ text, lang }: Tokens.Code): string {
  const language = /^[\w+#-]+/.exec(lang ?? "")?.[0];
  if (!language) return codeBlock(`<pre><code>${escape(text)}</code></pre>`);
  if (language === "mermaid" && drawDiagrams) {
    const image = diagram(text);
    if (image) return `<p><img class="mermaid-diagram" src="${escape(image)}" alt="Diagram"></p>`;
  }
  if (language !== "mermaid") needHighlighter();
  if (hljs?.getLanguage(language)) {
    const html = hljs.highlight(text, { language, ignoreIllegals: true }).value;
    return codeBlock(`<pre><code class="hljs language-${language}">${html}</code></pre>`);
  }
  return codeBlock(`<pre><code class="language-${language}">${escape(text)}</code></pre>`);
}

function tex(source: string, raw: string, displayMode: boolean): string {
  needKatex();
  if (!katex) return escape(raw);
  return katex.renderToString(source, {
    displayMode,
    output: "html",
    throwOnError: false,
    trust: false,
    strict: "ignore",
  });
}

// `$$…$$` and `\[…\]` are display maths, `$…$` and `\(…\)` inline. A `$` opens only before a non-space and closes only
// after one, and not before a digit, so prices ("$5 and $10") stay text (pandoc's rule).
const inlineMath = [
  { pattern: /^\$\$([\s\S]+?)\$\$/, display: true },
  { pattern: /^\\\[([\s\S]+?)\\\]/, display: true },
  { pattern: /^\\\(([\s\S]+?)\\\)/, display: false },
  { pattern: /^\$(?!\s)((?:\\[\s\S]|[^\\$])+?)(?<!\s)\$(?!\d)/, display: false },
];

const math: TokenizerAndRendererExtension[] = [
  {
    name: "mathBlock",
    level: "block",
    tokenizer(src) {
      const match = /^(?:\$\$([\s\S]+?)\$\$|\\\[([\s\S]+?)\\\])[^\S\n]*(?:\n+|$)/.exec(src);
      if (match) return { type: "mathBlock", raw: match[0], text: match[1] ?? match[2], display: true };
    },
    renderer: (token) => `<p>${tex(token.text, token.raw.trim(), true)}</p>`,
  },
  {
    name: "math",
    level: "inline",
    start: (src) => /\$|\\[([]/.exec(src)?.index,
    tokenizer(src) {
      for (const { pattern, display } of inlineMath) {
        const match = pattern.exec(src);
        if (match) return { type: "math", raw: match[0], text: match[1], display };
      }
    },
    renderer: (token) => tex(token.text, token.raw, token.display),
  },
];

// A work item's id becomes a link to it showing its title, once it's found to be one of the user's items; a link to
// `/work/<id>` (or this site's URL of one) whose text is only the id shows the title too.
const workLink = (id: string, html: string) => `<a href="${escape(workHref(id))}">${html}</a>`;

const workRef: TokenizerAndRendererExtension = {
  name: "workRef",
  level: "inline",
  start(src) {
    const index = src.search(bareId);
    return index < 0 ? undefined : index;
  },
  tokenizer(src) {
    if (this.lexer.state.inLink) return;
    const match = leadingId.exec(src);
    if (match) return { type: "workRef", raw: match[0], id: match[0] };
  },
  renderer(token) {
    const title = workTitle(token.id);
    return title ? workLink(token.id, escape(title)) : escape(token.raw);
  },
};

function workItemLink(this: Renderer, token: Tokens.Link): string | false {
  const id = workRefId(token.href);
  if (!id) return false;
  const title = workTitle(id);
  if (title === null) return false;
  const onlyId = token.autolink || workRefId(token.text) === id;
  return workLink(id, onlyId ? escape(title ?? token.text) : this.parser.parseInline(token.tokens));
}

function workItemCode({ text }: Tokens.Codespan): string | false {
  const id = workRefId(text);
  const title = id && workTitle(id);
  return id && title ? workLink(id, escape(title)) : false;
}

const renderer = {
  link: workItemLink,
  codespan: workItemCode,
  html: ({ text }: Tokens.HTML | Tokens.Tag) => escape(text),
  // An image that isn't inline would be fetched by the browser from a URL the author chose; it's a link instead.
  image: ({ href, title, text }: Tokens.Image) =>
    inlineImage(href)
      ? `<img src="${escape(href)}" alt="${escape(text)}"${title ? ` title="${escape(title)}"` : ""}>`
      : link(href, text || href),
  // Task lists would be form controls.
  checkbox: ({ checked }: Tokens.Checkbox) => (checked ? "☑ " : "☐ "),
  code,
};

const extensions = [...math, workRef];
const prose = new Marked({ gfm: true, breaks: false, renderer, extensions });
// People type single newlines and expect them kept.
const typed = new Marked({ gfm: true, breaks: true, renderer, extensions });

const ALLOWED_TAGS = [
  "a",
  "blockquote",
  "br",
  "code",
  "del",
  "div",
  "em",
  "h1",
  "h2",
  "h3",
  "h4",
  "h5",
  "h6",
  "hr",
  "img",
  "li",
  "ol",
  "p",
  "pre",
  "strong",
  "table",
  "tbody",
  "td",
  "th",
  "thead",
  "tr",
  "ul",
  // Highlighted code and KaTeX; the hooks below keep their classes and styles to them.
  "span",
  "svg",
  "path",
  "line",
];
const ALLOWED_ATTR = ["href", "title", "src", "alt", "align", "start", "class", "style", "aria-hidden"];
// KaTeX draws some symbols (roots, long arrows) as SVG.
const KATEX_SVG_ATTR = ["width", "height", "viewbox", "preserveaspectratio", "d", "x1", "x2", "y1", "y2", "stroke-width"];
const KATEX_SVG = new Set(["SVG", "PATH", "LINE", "svg", "path", "line"]);

const inKatex = (node: Element) => node.closest(".katex, .katex-error") !== null;

function allowedClass(node: Element, name: string): boolean {
  switch (node.tagName) {
    case "CODE":
      return name === "hljs" || /^language-[\w+#-]+$/.test(name);
    case "SPAN":
      // The highlighter's scopes (`hljs-title`, with sub-scopes like `function_`), and KaTeX's.
      return /^hljs-[\w-]+$|^[a-z]+_+$|^katex(-[\w-]+)?$/.test(name) || inKatex(node);
    case "IMG":
      return name === "mermaid-diagram";
    case "DIV":
      return name === "code-block";
    default:
      return false;
  }
}

const purify = DOMPurify(window);
purify.addHook("uponSanitizeElement", (node, data) => {
  if (KATEX_SVG.has(data.tagName) && !(node.parentElement && inKatex(node.parentElement))) (node as Element).remove();
});
purify.addHook("uponSanitizeAttribute", (node, data) => {
  if (data.attrName === "class") {
    data.attrValue = data.attrValue
      .split(/\s+/)
      .filter((name) => allowedClass(node, name))
      .join(" ");
    data.keepAttr = data.attrValue !== "";
  } else if (data.attrName === "style" || data.attrName === "aria-hidden") {
    // KaTeX sizes and places its spans with inline styles.
    data.keepAttr = inKatex(node) && !/url\(/i.test(data.attrValue);
  } else if (KATEX_SVG_ATTR.includes(data.attrName)) {
    data.forceKeepAttr = KATEX_SVG.has(node.tagName) && inKatex(node);
  }
});
purify.addHook("afterSanitizeAttributes", (node) => {
  // A link to a work item opens it here; any other leaves the app.
  if (node.tagName === "A" && !/^\/work\/[0-9a-f-]{36}$/i.test(node.getAttribute("href") ?? "")) {
    node.setAttribute("target", "_blank");
    node.setAttribute("rel", "noopener noreferrer");
  }
  if (node.tagName === "IMG" && !inlineImage(node.getAttribute("src") ?? "")) {
    node.removeAttribute("src");
  }
});

/** `diagrams`: draw Mermaid diagrams, which a message still streaming in leaves as their source. */
export function renderMarkdown(text: string, { breaks = false, diagrams = true } = {}): string {
  void loaded.version;
  drawDiagrams = diagrams;
  const html = (breaks ? typed : prose).parse(text, { async: false });
  return purify.sanitize(html, {
    ALLOWED_TAGS,
    ALLOWED_ATTR,
    ALLOW_DATA_ATTR: false,
    ALLOW_ARIA_ATTR: false,
    // Links go to the web or a mail client, or stay on this site; not `tel:`, `ftp:` and the like.
    ALLOWED_URI_REGEXP:
      /^(?:https?:|mailto:|[^a-z]|[a-z+.-]+(?:[^a-z+.\-:]|$))/i,
  });
}
