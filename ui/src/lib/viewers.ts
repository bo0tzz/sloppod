/**
 * Viewers for shown files (ADR 34, 2026-12-24): the kinds of file a built-in viewer renders. A viewer runs on the
 * session's files host, never on the UI's origin: the UI frames its page there (`viewerPath`) for a file one takes,
 * and the page (`src/viewers`) picks the viewer to run from this same list. Adding one is an entry here and its code
 * there. Owners don't add viewers; what a file opens in is theirs to extend through "Open in …" handlers.
 */
import { accepts } from './open-handlers.ts';

export const VIEWERS = [
  {
    id: 'model',
    name: '3D model',
    accepts: ['stl', 'obj', '3mf'],
    // Every triangle is held twice while it's handed to the GPU; past this, the tab could run out of memory.
    maxBytes: 50 * 1024 * 1024,
    preview: false,
  },
  {
    id: 'markdown',
    name: 'Markdown',
    accepts: ['md', 'markdown', 'text/markdown'],
    maxBytes: 2 * 1024 * 1024,
    preview: true,
  },
] as const satisfies readonly {
  id: string;
  name: string;
  accepts: readonly string[];
  maxBytes: number;
  /** Inline, it shows the top of the file, still, and a click opens the whole of it in the pane. */
  preview: boolean;
}[];

export type Viewer = (typeof VIEWERS)[number];
export type ViewerId = Viewer['id'];

/** `size`, where it's known, leaves a file over a viewer's cap to open as it is. */
type File = { name: string; content_type: string; size?: number };

export const viewerFor = (file: File): Viewer | null =>
  VIEWERS.find((viewer) => accepts(viewer, file) && (file.size ?? 0) <= viewer.maxBytes) ?? null;

/**
 * Where a shown file's viewer page is on its session's files host, in the UI's theme. Inline, in a card, it leaves the
 * wheel and vertical swipes to the chat's scrolling.
 */
export const viewerPath = (file: { id: string; name: string }, dark: boolean, inline = false) =>
  `/_sloppod/view/${file.id}/${encodeURIComponent(file.name)}?theme=${dark ? 'dark' : 'light'}${inline ? '&inline' : ''}`;
