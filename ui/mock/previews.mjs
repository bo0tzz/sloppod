// A stand-in for the preview origin (ADR 34), so the pane can be tested against the mock: a server of its own on
// 127.0.0.1, which is another origin than the UI's `localhost`, as preview hosts are. The runtime gives each port and
// each session's files a host of its own; here one server stands in for all of them, by path (`/s/<session>/<target>`).
// Tokens are one-time, as the runtime's are, but there's no login cookie: the iframe on another site wouldn't keep it.

import { randomBytes } from 'node:crypto';
import { readFile } from 'node:fs/promises';
import http from 'node:http';
import { extname, join, normalize } from 'node:path';
import { fileURLToPath } from 'node:url';

/** The viewers' build (`npm run build`), which the runtime serves on files hosts (ADR 34, 2026-12-24). */
const VIEWERS = fileURLToPath(new URL('../build-viewers', import.meta.url));
const ASSET_TYPES = { '.js': 'text/javascript', '.css': 'text/css' };

/** The token minted for each login not yet traded: `{session, target, path, uiOrigin}`. */
const tokens = new Map();
let origin = '';

/** What a port in the mock's sessions serves: a page that says which port, and whether its script reached the UI. */
function portPage(session, port) {
  return `<!doctype html><html><head><meta charset="utf-8"><title>Port ${port}</title></head><body>
<h1 id="served">Served on port ${port} of ${session.slice(0, 8)}</h1>
<p>Parent: <span id="parent">unknown</span></p>
<script>
  try { void window.parent.document.body; document.getElementById('parent').textContent = 'reached'; }
  catch (e) { document.getElementById('parent').textContent = 'blocked'; }
</script>
</body></html>`;
}

/** The preview policy, as the runtime sends it: the page's loads stay on its host, and only the UI frames it. */
const policy = (uiOrigin) =>
  `default-src 'self' data: blob: 'unsafe-inline' 'unsafe-eval'; connect-src 'self'; form-action 'self'; base-uri 'self'; frame-ancestors ${uiOrigin}`;

/** How the files host serves a type, as the runtime does: as itself where a browser shows it, else an attachment. */
function paneType(type) {
  if (['image/png', 'image/jpeg', 'image/gif', 'image/webp', 'image/svg+xml', 'text/html', 'application/pdf', 'application/json'].includes(type)) return type;
  if (type.startsWith('text/')) return 'text/plain; charset=utf-8';
  return null;
}

/**
 * Starts the stand-in; resolves to its origin once it listens. `shown` is the mock's shown files and their bytes, by id,
 * and those deleted from the workspace, which it serves from their copies as the runtime does, marking them `gone`.
 * and publications' snapshots, by id.
 * @param {{ files: Map<string, any>, bytes: Map<string, Buffer>, deleted: Set<string>, snapshots: Map<string, any> }} shown
 */
export function startPreviewHost(shown) {
  const server = http.createServer((req, res) => {
    const url = new URL(req.url ?? '/', 'http://127.0.0.1');
    if (url.pathname === '/_sloppod/auth') {
      const token = url.searchParams.get('token') ?? '';
      const login = tokens.get(token);
      tokens.delete(token);
      if (!login) {
        res.writeHead(403, { 'content-type': 'text/html' });
        return res.end('<h1>Open this preview from sloppod</h1>');
      }
      const back = `/s/${login.session}/${login.target}${login.path}${login.path.includes('?') ? '&' : '?'}ui=${encodeURIComponent(login.uiOrigin)}`;
      res.writeHead(303, { location: back, 'referrer-policy': 'no-referrer', 'cache-control': 'no-store' });
      return res.end();
    }
    // The viewers' scripts, at the root as on a files host: the page names them by absolute path.
    if (url.pathname.startsWith('/_sloppod/viewers/assets/')) {
      const path = normalize(url.pathname.slice('/_sloppod/viewers/assets/'.length));
      if (path.startsWith('..')) {
        res.writeHead(404);
        return res.end();
      }
      return readFile(join(VIEWERS, 'assets', path)).then(
        (bytes) => {
          res.writeHead(200, { 'content-type': ASSET_TYPES[extname(path)] ?? 'application/octet-stream', 'cache-control': 'no-store' });
          res.end(bytes);
        },
        () => {
          res.writeHead(404);
          res.end();
        },
      );
    }
    const parts = url.pathname.split('/');
    // /s/<session>/<target>/…
    if (parts[1] !== 's' || parts.length < 4) {
      res.writeHead(404);
      return res.end('not a preview');
    }
    const [, , session, target] = parts;
    const uiOrigin = url.searchParams.get('ui') ?? "'none'";
    const headers = { 'content-security-policy': policy(uiOrigin), 'cache-control': 'no-store', 'x-content-type-options': 'nosniff' };
    if (target !== 'files') {
      res.writeHead(200, { ...headers, 'content-type': 'text/html; charset=utf-8' });
      return res.end(portPage(session, target));
    }
    // A publication's snapshot under review (ADR 34, 2026-12-22): a site's files at their paths, with nothing that runs.
    if (parts[4] === 'published') {
      const snapshot = shown.snapshots.get(parts[5]);
      const path = parts.slice(6).map(decodeURIComponent).join('/');
      const file = snapshot?.files?.[path] ?? (snapshot && path === snapshot.name ? { type: snapshot.type, bytes: snapshot.bytes } : undefined);
      if (!file) {
        res.writeHead(404, headers);
        return res.end('No such file');
      }
      // As the runtime: assets only from the reviewed snapshot's own prefix.
      const assets = `http://${req.headers.host}/s/${parts[2]}/files/published/${parts[5]}/`;
      res.writeHead(200, {
        'content-type': file.type,
        'cache-control': 'no-store',
        'x-content-type-options': 'nosniff',
        'content-security-policy': `default-src 'none'; img-src ${assets} data:; style-src ${assets} 'unsafe-inline'; font-src ${assets}; media-src ${assets}; form-action 'none'; base-uri 'none'; frame-ancestors ${uiOrigin}`,
      });
      return res.end(file.bytes);
    }
    // A shown file's viewer page: the same page for every file, which reads it from beside it.
    if (parts[4] === '_sloppod' && parts[5] === 'view') {
      return readFile(join(VIEWERS, 'index.html')).then(
        (page) => {
          res.writeHead(200, { ...headers, 'content-type': 'text/html; charset=utf-8' });
          res.end(page);
        },
        () => {
          res.writeHead(404, headers);
          res.end('No viewer here: build the viewers first');
        },
      );
    }
    const [, , , , id, name] = parts;
    const file = shown.files.get(id);
    if (!file || file.session_id !== session || decodeURIComponent(name ?? '') !== file.name) {
      res.writeHead(404, headers);
      return res.end('No such file');
    }
    if (file.retracted_at) {
      res.writeHead(410, headers);
      return res.end(`The agent took this file back: ${file.retraction_reason}`);
    }
    file.gone = shown.deleted.has(id);
    const type = paneType(file.content_type);
    res.writeHead(200, {
      ...headers,
      'content-type': type ?? 'application/octet-stream',
      'content-disposition': type ? 'inline' : `attachment; filename*=UTF-8''${encodeURIComponent(file.name)}`,
    });
    return res.end(shown.bytes.get(id));
  });
  return new Promise((resolve) => {
    server.listen(0, '127.0.0.1', () => {
      origin = `http://127.0.0.1:${server.address().port}`;
      resolve(origin);
    });
  });
}

/** `POST /sessions/{id}/previews`: a one-time login URL for a port (`{port}`) or the files host (`{files: true}`). */
export function mintPreview(session, body, uiOrigin) {
  const target = body.files ? 'files' : String(body.port);
  const token = randomBytes(16).toString('hex');
  tokens.set(token, { session, target, path: body.path ?? '/', uiOrigin });
  return { url: `${origin}/_sloppod/auth?token=${token}` };
}
