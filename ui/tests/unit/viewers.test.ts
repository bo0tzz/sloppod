// Unit tests of the viewer registry (src/lib/viewers.ts) and of parsing models for the 3D viewer, run in Node.
import assert from 'node:assert/strict';
import { test } from 'node:test';
import { viewerFor, viewerPath } from '../../src/lib/viewers.ts';
import { zipSync } from 'three/addons/libs/fflate.module.js';
import { formatOf, inspect3mf, parseObj, parseStl } from '../../src/viewers/model-parse.ts';
import { readCapped } from '../../src/viewers/read.ts';
import { reachable } from '../../src/viewers/links.ts';

test('a 3D model gets the model viewer by its extension, whatever its case or type', () => {
  for (const name of ['part.stl', 'PART.STL', 'scene.obj', 'plate.3mf']) {
    assert.equal(viewerFor({ name, content_type: 'application/octet-stream' })?.id, 'model', name);
  }
});

test('Markdown gets the Markdown viewer by its extension or its type', () => {
  for (const [name, type] of [
    ['README.md', 'text/markdown'],
    ['NOTES.MD', 'application/octet-stream'],
    ['plan.markdown', 'text/plain; charset=utf-8'],
    ['notes', 'text/markdown; charset=utf-8'],
  ]) {
    assert.equal(viewerFor({ name, content_type: type })?.id, 'markdown', name);
  }
  assert.equal(viewerFor({ name: 'README.md', content_type: '' })?.preview, true);
  assert.equal(viewerFor({ name: 'part.stl', content_type: '' })?.preview, false);
  assert.equal(viewerFor({ name: 'huge.md', content_type: 'text/markdown', size: 3 * 1024 * 1024 }), null, 'over the cap, it opens as text');
  assert.equal(viewerFor({ name: 'ok.md', content_type: 'text/markdown', size: 1024 })?.id, 'markdown');
});

test('other files get no viewer, raster images included, which show inline on their own', () => {
  for (const [name, type] of [
    ['part.step', 'application/octet-stream'],
    ['chart.png', 'image/png'],
    ['page.html', 'text/html'],
    ['stl', 'text/plain'],
    ['model.stl.txt', 'text/plain; charset=utf-8'],
    ['README.md.txt', 'text/plain; charset=utf-8'],
    ['notes.mdx', 'text/plain; charset=utf-8'],
  ]) {
    assert.equal(viewerFor({ name, content_type: type }), null, name);
  }
});

test("a viewer's page is on the files host beside its file, its name encoded, in the UI's theme", () => {
  const file = { id: '0b5d7f1e-3c2a-4e8f-9a6b-1d2c3e4f5a6b', name: 'my part #2.stl' };
  assert.equal(viewerPath(file, true), `/_sloppod/view/${file.id}/my%20part%20%232.stl?theme=dark`);
  assert.equal(viewerPath(file, false), `/_sloppod/view/${file.id}/my%20part%20%232.stl?theme=light`);
  assert.equal(viewerPath(file, false, true), `/_sloppod/view/${file.id}/my%20part%20%232.stl?theme=light&inline`);
});

test("a model's format is its extension", () => {
  assert.equal(formatOf('a.STL'), 'stl');
  assert.equal(formatOf('a.3mf'), '3mf');
  assert.equal(formatOf('a.step'), null);
});

const triangle = (z: number) => ` facet normal 0 0 1\n  outer loop\n   vertex 0 0 ${z}\n   vertex 10 0 ${z}\n   vertex 0 5 ${z}\n  endloop\n endfacet\n`;

test('an ASCII STL parses to its triangles and its bounds', () => {
  const stl = new TextEncoder().encode(`solid t\n${triangle(0)}${triangle(2)}endsolid t\n`);
  const model = parseStl(stl.buffer);
  assert.equal(model.triangles, 2);
  assert.deepEqual(model.min, [0, 0, 0]);
  assert.deepEqual(model.max, [10, 5, 2]);
});

test('a binary STL parses too', () => {
  const buffer = new ArrayBuffer(84 + 50);
  const view = new DataView(buffer);
  view.setUint32(80, 1, true);
  const vertices = [0, 0, 0, 4, 0, 0, 0, 3, 7];
  vertices.forEach((value, i) => view.setFloat32(84 + 12 + i * 4, value, true));
  const model = parseStl(buffer);
  assert.equal(model.triangles, 1);
  assert.deepEqual(model.max, [4, 3, 7]);
});

test('an OBJ parses its faces, quads as two triangles', () => {
  const obj = 'v 0 0 0\nv 1 0 0\nv 1 1 0\nv 0 1 0\nf 1 2 3 4\n';
  const model = parseObj(new TextEncoder().encode(obj).buffer);
  assert.equal(model.triangles, 2);
  assert.deepEqual(model.max, [1, 1, 0]);
});

test('a file with no triangles is refused', () => {
  assert.throws(() => parseObj(new TextEncoder().encode('# nothing\n').buffer), /no triangles/);
});

/** A stream of `chunks` chunks of `size` bytes, with no `Content-Length`, as a large file served live is. */
function streamed(chunks: number, size: number) {
  let sent = 0;
  let cancelled = false;
  const body = new ReadableStream<Uint8Array>({
    pull(controller) {
      if (sent++ < chunks) controller.enqueue(new Uint8Array(size));
      else controller.close();
    },
    cancel() {
      cancelled = true;
    },
  });
  return { response: new Response(body), sent: () => sent, cancelled: () => cancelled };
}

test('a body over the limit is refused as it streams, without reading the rest', async () => {
  const file = streamed(100, 1000);
  assert.equal(await readCapped(file.response, 2500), null);
  assert.equal(file.cancelled(), true);
  assert.ok(file.sent() < 10, `read ${file.sent()} chunks`);
});

test('a body within the limit is read whole', async () => {
  const bytes = await readCapped(streamed(3, 1000).response, 3000);
  assert.equal(bytes?.byteLength, 3000);
});

test('a declared length over the limit is refused before reading', async () => {
  const response = new Response('x'.repeat(10), { headers: { 'content-length': '5000' } });
  assert.equal(await readCapped(response, 100), null);
});

const threeMf = (unit: string | null, extra = 0) =>
  zipSync({
    '3D/3dmodel.model': new TextEncoder().encode(
      `<?xml version="1.0"?><model ${unit ? `unit="${unit}" ` : ''}xmlns="http://schemas.microsoft.com/3dmanufacturing/core/2015/02"></model>`,
    ),
    'Metadata/padding.bin': new Uint8Array(extra),
  }).buffer;

test("a 3MF's declared unit is read, millimetres by default", () => {
  assert.equal(inspect3mf(threeMf('inch')), 25.4);
  assert.equal(inspect3mf(threeMf('centimeter')), 10);
  assert.equal(inspect3mf(threeMf(null)), 1);
});

test('a 3MF that expands past the limit is refused before it is inflated', () => {
  assert.throws(() => inspect3mf(threeMf(null, 100_000), 50_000), /expands to over/);
  assert.doesNotThrow(() => inspect3mf(threeMf(null, 10_000), 50_000));
});

test('a link in a viewed document goes only to the web or a mail client', () => {
  for (const href of ['https://example.com/a', 'HTTP://example.com', ' mailto:me@example.com']) assert.equal(reachable(href), true, href);
  for (const href of ['docs/design.md', '../x.md', '/abs/path', '#steps', '//example.com/x', 'javascript:alert(1)', 'data:text/html,hi', 'ftp://x', '']) {
    assert.equal(reachable(href), false, href);
  }
});
