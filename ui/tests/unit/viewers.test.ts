// Unit tests of the viewer registry (src/lib/viewers.ts) and of parsing models for the 3D viewer, run in Node.
import assert from 'node:assert/strict';
import { test } from 'node:test';
import { viewerFor, viewerPath } from '../../src/lib/viewers.ts';
import { formatOf, parseObj, parseStl } from '../../src/viewers/model-parse.ts';

test('a 3D model gets the model viewer by its extension, whatever its case or type', () => {
  for (const name of ['part.stl', 'PART.STL', 'scene.obj', 'plate.3mf']) {
    assert.equal(viewerFor({ name, content_type: 'application/octet-stream' })?.id, 'model', name);
  }
});

test('other files get no viewer, raster images included, which show inline on their own', () => {
  for (const [name, type] of [
    ['part.step', 'application/octet-stream'],
    ['chart.png', 'image/png'],
    ['page.html', 'text/html'],
    ['stl', 'text/plain'],
    ['model.stl.txt', 'text/plain; charset=utf-8'],
  ]) {
    assert.equal(viewerFor({ name, content_type: type }), null, name);
  }
});

test("a viewer's page is on the files host beside its file, its name encoded, in the UI's theme", () => {
  const file = { id: '0b5d7f1e-3c2a-4e8f-9a6b-1d2c3e4f5a6b', name: 'my part #2.stl' };
  assert.equal(viewerPath(file, true), `/_sloppod/view/${file.id}/my%20part%20%232.stl?theme=dark`);
  assert.equal(viewerPath(file, false), `/_sloppod/view/${file.id}/my%20part%20%232.stl?theme=light`);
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
