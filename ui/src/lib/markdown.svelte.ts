import { type Renderer, type TokenizerAndRendererExtension, type Tokens } from "marked";
import { Theme, themeManager } from "@immich/ui";
import { escape, markdownRenderer, type RenderOptions } from "./markdown-render.ts";
import { bareId, leadingId, workHref, workRefId, workTitle } from "./work-refs.svelte.ts";

// Rendering reads `loaded.version`, so a component that rendered before a chunk landed re-renders when it does.
const loaded = $state({ version: 0 });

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

const render = markdownRenderer({
  dark: () => themeManager.value === Theme.Dark,
  onLoad: () => loaded.version++,
  renderer: { link: workItemLink, codespan: workItemCode },
  extensions: [workRef],
  // A link to a work item opens it here; any other leaves the app.
  link(anchor) {
    if (!/^\/work\/[0-9a-f-]{36}$/i.test(anchor.getAttribute("href") ?? "")) {
      anchor.setAttribute("target", "_blank");
      anchor.setAttribute("rel", "noopener noreferrer");
    }
  },
});

export function renderMarkdown(text: string, options: RenderOptions = {}): string {
  void loaded.version;
  return render(text, options);
}
