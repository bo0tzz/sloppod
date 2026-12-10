import type { ToolItem, TranscriptItem } from './acp/transcript.svelte.ts';
import type { Shown, ShownFile, ShownPort } from './api.ts';
import { resultId } from './highlights.ts';

/** The raster images that show inline in the chat; any other kind is a card with a download (ADR 34). */
export const INLINE_TYPES = ['image/png', 'image/jpeg', 'image/gif', 'image/webp'];

const SHOWN_ID = /\(shown ([0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12})\)/;

/** A call to one of sloppod's tools: `mcp__sloppod__<name>` (Claude Code), `mcp.sloppod.<name>` (Codex), or bare. */
const isCall = (item: TranscriptItem, name: string): item is ToolItem =>
  item.type === 'tool' && new RegExp(`^(mcp__sloppod__|mcp\\.sloppod\\.)?${name}$`).test(item.title);

export const isPort = (shown: Shown): shown is ShownPort => 'port' in shown;

/**
 * The shown file or port each completed `show_user` call in the transcript made, by the call's id: its result names
 * the record (`Shown (shown <id>). …`), which the runtime keeps (`GET /sessions/{id}/shown`). A call whose record isn't
 * loaded yet, or that failed, shows as a tool call.
 */
export function matchShown(items: TranscriptItem[], shown: Shown[]): Map<string, Shown> {
  const byId = new Map(shown.map((item) => [item.id, item]));
  const matched = new Map<string, Shown>();
  for (const item of items) {
    if (!isCall(item, 'show_user') || item.status !== 'completed') continue;
    const id = resultId(item, SHOWN_ID);
    const record = id ? byId.get(id) : undefined;
    if (record) matched.set(item.toolCallId, record);
  }
  return matched;
}

/** How many `show_user` and `retract_shown` calls have completed: when it grows, the records are fetched again. */
export const shownCalls = (items: TranscriptItem[]) =>
  items.filter((item) => (isCall(item, 'show_user') || isCall(item, 'retract_shown')) && item.status === 'completed').length;

/** Where a shown file is served on the UI's origin: inline (raster images only), or as a download. */
export function shownUrl(file: ShownFile, download = false): string {
  const base = `/api/v1/sessions/${encodeURIComponent(file.session_id)}/shown/${encodeURIComponent(file.id)}`;
  return download ? `${base}?download` : base;
}

/** Where a shown file is on its session's files host: `/<shown id>/<file name>`. */
export const filesPath = (file: ShownFile) => `/${file.id}/${encodeURIComponent(file.name)}`;

/** The ports the session has shown and not taken back, each once, in the order first shown: the header's list. */
export function shownPorts(shown: Shown[]): ShownPort[] {
  const ports = new Map<number, ShownPort>();
  for (const item of shown) {
    if (isPort(item) && item.retracted_at === undefined) ports.set(item.port, item);
  }
  return [...ports.values()];
}

/** What the pane beside the chat shows: one of the session's ports, or a shown file on its files host. */
export type PaneTarget = { kind: 'port'; port: ShownPort } | { kind: 'file'; file: ShownFile };

export const paneTitle = (target: PaneTarget) =>
  target.kind === 'port' ? (target.port.title ?? `Port ${target.port.port}`) : (target.file.title ?? target.file.name);

/** What to mint a one-time login for, as the API takes it, for what the pane shows. */
export const paneLogin = (target: PaneTarget) =>
  target.kind === 'port' ? { port: target.port.port } : { files: true as const, path: filesPath(target.file) };
