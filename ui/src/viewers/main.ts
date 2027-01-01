// A shown file's viewer page, on the session's files host (ADR 34, 2026-12-24). It's at
// `/_sloppod/view/<shown id>/<file name>` and reads the file from beside it, `/<shown id>/<file name>`, relative to its
// own path so it works under the mock's prefix too.
import { viewerFor, type ViewerId } from '../lib/viewers.ts';
import { readCapped } from './read.ts';

export type Show = (root: HTMLElement, bytes: ArrayBuffer, name: string, inline: boolean) => Promise<{ summary: string; detail: Record<string, string> }>;

const VIEWERS: Record<ViewerId, () => Promise<{ show: Show }>> = {
  model: () => import('./model.ts'),
  markdown: () => import('./markdown.ts'),
};

const message = document.getElementById('message')!;
const root = document.getElementById('viewer')!;

function fail(text: string) {
  document.body.dataset.state = 'error';
  root.replaceChildren();
  message.textContent = text;
}

const WHY: Record<number, string> = {
  404: 'No such file.',
  410: 'The agent took this file back.',
  503: "This file can't be opened now.",
};

async function run() {
  const theme = new URLSearchParams(location.search).get('theme');
  const dark = theme ? theme === 'dark' : matchMedia('(prefers-color-scheme: dark)').matches;
  document.documentElement.classList.toggle('dark', dark);

  const segments = location.pathname.split('/');
  const [id, encoded] = segments.slice(-2);
  const name = decodeURIComponent(encoded ?? '');
  document.title = name;
  const response = await fetch(new URL(`../../../${id}/${encoded}`, location.href), { cache: 'no-store' });
  if (!response.ok) return fail(WHY[response.status] ?? `It couldn't be read (${response.status}).`);
  const viewer = viewerFor({ name, content_type: response.headers.get('content-type') ?? '' });
  if (!viewer) return fail('No viewer takes this kind of file.');
  const tooBig = `It's over ${viewer.maxBytes / 1024 / 1024} MB, too large to view here: download it instead.`;
  const bytes = await readCapped(response, viewer.maxBytes);
  if (!bytes) return fail(tooBig);
  const { show } = await VIEWERS[viewer.id]();
  const shown = await show(root, bytes, name, new URLSearchParams(location.search).has('inline'));
  if (shown.summary) {
    const overlay = document.createElement('div');
    overlay.className = 'overlay';
    overlay.dataset.testid = 'viewer-summary';
    overlay.textContent = shown.summary;
    root.append(overlay);
  }
  Object.assign(document.body.dataset, shown.detail);
  document.body.dataset.state = 'ready';
}

run().catch((error) => fail(`It couldn't be shown: ${error instanceof Error ? error.message : String(error)}`));
