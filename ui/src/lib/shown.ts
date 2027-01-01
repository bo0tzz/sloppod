import { sloppodTool, type ToolItem, type TranscriptItem } from './acp/transcript.svelte.ts';
import type { Publication, Shown, ShownFile, ShownPort } from './api.ts';
import { resultId } from './highlights.ts';
import { viewerFor, viewerPath } from './viewers.ts';

/** The raster images that show inline in the chat; any other kind is a card with a download (ADR 34). */
export const INLINE_TYPES = ['image/png', 'image/jpeg', 'image/gif', 'image/webp'];

const SHOWN_ID = /\(shown ([0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12})\)/;

const isCall = (item: TranscriptItem, name: string): item is ToolItem => item.type === 'tool' && sloppodTool(item) === name;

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

/** What to mint a one-time login for, as the API takes it, for what the pane shows: a file a viewer takes, in its viewer. */
export function paneLogin(target: PaneTarget, dark = false) {
  if (target.kind === 'port') return { port: target.port.port };
  const path = viewerFor(target.file) ? viewerPath(target.file, dark) : filesPath(target.file);
  return { files: true as const, path };
}

/** A link that opens what the pane shows in a tab of its own, minting its one-time login when it's followed. */
export const openUrl = (target: PaneTarget) => {
  const shown = target.kind === 'port' ? target.port : target.file;
  return `/sessions/${encodeURIComponent(shown.session_id)}/open/${encodeURIComponent(shown.id)}`;
};

/** A plain left click, which opens the pane; any other leaves the link to the browser (a new tab, its menu). */
export const plainClick = (event: MouseEvent) =>
  event.button === 0 && !event.ctrlKey && !event.metaKey && !event.shiftKey && !event.altKey;

/** A publication's link as it's shared: absolute, on this origin when the runtime gave only a path. */
export const publicLink = (publication: Publication) => new URL(publication.url, window.location.origin).href;

/** Where a publication's snapshot is served to its owner, to review before it's published. */
export const snapshotUrl = (snapshot: string) => `/api/v1/publications/snapshots/${encodeURIComponent(snapshot)}`;

/** Where a file of a publication's snapshot is reviewed on the session's files host (ADR 34, 2026-12-22). */
export const reviewPath = (snapshot: string, path: string) =>
  `/published/${encodeURIComponent(snapshot)}/${path.split('/').map(encodeURIComponent).join('/')}`;

/** One of a snapshot's files, for its owner to download, whatever its type. */
export const snapshotFileUrl = (snapshot: string, path: string) =>
  `${snapshotUrl(snapshot)}/files/${path.split('/').map(encodeURIComponent).join('/')}`;
