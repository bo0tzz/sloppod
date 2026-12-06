import { SvelteMap } from 'svelte/reactivity';
import { api } from './api.ts';

// Work items are referred to in messages by id: as a Markdown link to `/work/<id>` with the item's title (what the
// composer makes of a pasted link and what sessions are told to write), or as the bare id. Only ids of the user's own
// items become links; any other id (a session's, a proposal's, someone else's item) stays the text it was.

const ID = '[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}';
/** An id on its own, not part of a longer word. */
export const bareId = new RegExp(`(?<![\\w-])${ID}(?![\\w-])`, 'i');
/** An id at the start of a text, ending there or before a character that can't continue it. */
export const leadingId = new RegExp(`^${ID}(?![\\w-])`, 'i');
const exactId = new RegExp(`^${ID}$`, 'i');
const workPath = new RegExp(`^/work/(${ID})/?$`, 'i');

/** Titles by id: a string once found, null for an id that isn't one of the user's items. */
const titles = new SvelteMap<string, string | null>();
const lookups = new Map<string, Promise<string | null>>();

/** The item's title, looked up once; reactive, so whatever read it before the answer reads it again. */
export function workTitle(id: string): string | null | undefined {
  void findWorkTitle(id);
  return titles.get(id.toLowerCase());
}

export function findWorkTitle(id: string): Promise<string | null> {
  const key = id.toLowerCase();
  let lookup = lookups.get(key);
  if (!lookup) {
    lookup = api.getWorkItem(key).then(
      (item) => item.title,
      () => null,
    );
    lookup.then((title) => titles.set(key, title));
    lookups.set(key, lookup);
  }
  return lookup;
}

export const workHref = (id: string) => `/work/${id.toLowerCase()}`;

/**
 * The item a reference points at: a bare id, a path `/work/<id>`, or a URL of this site's to one. Any other URL, though
 * it ends the same, is someone else's.
 */
export function workRefId(ref: string): string | null {
  const text = ref.trim();
  if (exactId.test(text)) return text.toLowerCase();
  let url: URL;
  try {
    url = new URL(text, window.location.origin);
  } catch {
    return null;
  }
  if (url.origin !== window.location.origin || url.search || url.hash) return null;
  if (!text.startsWith('/') && !/^https?:\/\//i.test(text)) return null;
  return workPath.exec(url.pathname)?.[1].toLowerCase() ?? null;
}

/** An item as written in a message: a Markdown link, which shows its title and gives the agent its id. */
export function workMarkdown(id: string, title: string): string {
  return `[${title.replace(/[\\[\]]/g, '\\$&').replace(/\s+/g, ' ')}](${workHref(id)})`;
}

/** The distinct ids in a text, in order. */
export function idsIn(text: string): string[] {
  return [...new Set([...text.matchAll(new RegExp(bareId, 'gi'))].map((match) => match[0].toLowerCase()))];
}

/**
 * The items a call of a work tool (`list_work`, `update_work`) is about: those its input names, and for `update_work`
 * the one its answer starts with, which for `add_item` is the new item.
 */
export function toolWorkIds(title: string, rawInput: unknown, output: string): string[] {
  const tool = /^mcp__sloppod__(list_work|update_work)$/.exec(title)?.[1];
  if (!tool) return [];
  const input = rawInput && typeof rawInput === 'object' ? (rawInput as Record<string, unknown>) : {};
  const ids = ['item', 'blocks', 'parent_id']
    .map((key) => input[key])
    .filter((value): value is string => typeof value === 'string' && exactId.test(value));
  if (tool === 'update_work') ids.push(...idsIn(output).slice(0, 1));
  return [...new Set(ids.map((id) => id.toLowerCase()))];
}
