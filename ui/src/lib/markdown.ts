import DOMPurify from 'dompurify';
import { Marked, type Tokens } from 'marked';

// Everything rendered here is hostile: an agent's words follow what it read, and a user pastes pages. Markdown is all
// that's meant to render, so raw HTML shows as the text it was written as, and what the sanitizer lets through is only
// what markdown produces.

const escapes: Record<string, string> = { '&': '&amp;', '<': '&lt;', '>': '&gt;', '"': '&quot;', "'": '&#39;' };
const escape = (text: string) => text.replace(/[&<>"']/g, (c) => escapes[c]);

/** An image is shown only when loading it can't send anything anywhere: this origin's, or inline data. */
function localImage(src: string): boolean {
  try {
    const url = new URL(src, location.origin);
    return url.protocol === 'data:' || url.origin === location.origin;
  } catch {
    return false;
  }
}

function link(href: string, text: string): string {
  return `<a href="${escape(href)}">${escape(text)}</a>`;
}

const renderer = {
  html: ({ text }: Tokens.HTML | Tokens.Tag) => escape(text),
  // Another origin's image would be fetched by the browser from a URL the author chose; it's a link instead.
  image: ({ href, title, text }: Tokens.Image) =>
    localImage(href)
      ? `<img src="${escape(href)}" alt="${escape(text)}"${title ? ` title="${escape(title)}"` : ''}>`
      : link(href, text || href),
  // Task lists would be form controls.
  checkbox: ({ checked }: Tokens.Checkbox) => (checked ? '☑ ' : '☐ '),
};

const prose = new Marked({ gfm: true, breaks: false, renderer });
// People type single newlines and expect them kept.
const typed = new Marked({ gfm: true, breaks: true, renderer });

const ALLOWED_TAGS = [
  'a', 'blockquote', 'br', 'code', 'del', 'em', 'h1', 'h2', 'h3', 'h4', 'h5', 'h6', 'hr', 'img', 'li', 'ol', 'p', 'pre',
  'strong', 'table', 'tbody', 'td', 'th', 'thead', 'tr', 'ul',
];
const ALLOWED_ATTR = ['href', 'title', 'src', 'alt', 'align', 'start'];

DOMPurify.addHook('afterSanitizeAttributes', (node) => {
  if (node.tagName === 'A') {
    node.setAttribute('target', '_blank');
    node.setAttribute('rel', 'noopener noreferrer');
  }
  if (node.tagName === 'IMG' && !localImage(node.getAttribute('src') ?? '')) {
    node.removeAttribute('src');
  }
});

export function renderMarkdown(text: string, { breaks = false } = {}): string {
  const html = (breaks ? typed : prose).parse(text, { async: false });
  return DOMPurify.sanitize(html, {
    ALLOWED_TAGS,
    ALLOWED_ATTR,
    ALLOW_DATA_ATTR: false,
    ALLOW_ARIA_ATTR: false,
    // Links go to the web or a mail client, or stay on this site; not `tel:`, `ftp:` and the like.
    ALLOWED_URI_REGEXP: /^(?:https?:|mailto:|[^a-z]|[a-z+.-]+(?:[^a-z+.\-:]|$))/i,
  });
}
