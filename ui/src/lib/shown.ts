import type { ToolItem, TranscriptItem } from './acp/transcript.svelte.ts';
import type { ShownFile } from './api.ts';
import { resultId } from './highlights.ts';

/** The raster images that show inline in the chat; any other kind is a card with a download (ADR 34). */
export const INLINE_TYPES = ['image/png', 'image/jpeg', 'image/gif', 'image/webp'];

const SHOWN_ID = /\(shown ([0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12})\)/;

/** A call to one of sloppod's tools: `mcp__sloppod__<name>` (Claude Code), `mcp.sloppod.<name>` (Codex), or bare. */
const isCall = (item: TranscriptItem, name: string): item is ToolItem =>
  item.type === 'tool' && new RegExp(`^(mcp__sloppod__|mcp\\.sloppod\\.)?${name}$`).test(item.title);

/**
 * The shown file each completed `show_user` call in the transcript made, by the call's id: its result names the record
 * (`Shown (shown <id>). …`), which the runtime keeps (`GET /sessions/{id}/shown`). A call whose record isn't loaded
 * yet, or that failed, shows as a tool call.
 */
export function matchShown(items: TranscriptItem[], shown: ShownFile[]): Map<string, ShownFile> {
  const byId = new Map(shown.map((file) => [file.id, file]));
  const matched = new Map<string, ShownFile>();
  for (const item of items) {
    if (!isCall(item, 'show_user') || item.status !== 'completed') continue;
    const id = resultId(item, SHOWN_ID);
    const file = id ? byId.get(id) : undefined;
    if (file) matched.set(item.toolCallId, file);
  }
  return matched;
}

/** How many `show_user` and `retract_shown` calls have completed: when it grows, the records are fetched again. */
export const shownCalls = (items: TranscriptItem[]) =>
  items.filter((item) => (isCall(item, 'show_user') || isCall(item, 'retract_shown')) && item.status === 'completed').length;

/** Where a shown file is served: inline (raster images only), or as a download. */
export function shownUrl(file: ShownFile, download = false): string {
  const base = `/api/v1/sessions/${encodeURIComponent(file.session_id)}/shown/${encodeURIComponent(file.id)}`;
  return download ? `${base}?download` : base;
}
