/** "Open in …" handlers (ADR 34, 2026-12-23): which apps a shown file opens in, and the URL that opens it there. */

/** What a handler takes and a file is, as far as matching them goes. */
type Accepting = { accepts: readonly string[] };
type Named = { name: string; content_type: string };

/** Whether a handler takes a file: by its extension, or by its media type (`image/*` for any image). */
export function accepts(handler: Accepting, file: Named): boolean {
  const dot = file.name.lastIndexOf('.');
  const extension = dot > 0 ? file.name.slice(dot + 1).toLowerCase() : '';
  const type = file.content_type.split(';')[0].trim().toLowerCase();
  return handler.accepts.some((entry) => {
    if (!entry.includes('/')) return entry === extension;
    if (entry.endsWith('/*')) return type.startsWith(entry.slice(0, -1));
    return entry === type;
  });
}

/** The URL that opens `link` in a handler's app: its template with every `{url}` replaced by the link, URL-encoded. */
export const handlerUrl = (template: string, link: string) => template.replaceAll('{url}', encodeURIComponent(link));
