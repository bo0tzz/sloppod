// Unit tests of matching "Open in …" handlers to files (src/lib/open-handlers.ts), run in Node: `npm run test:unit`.
import assert from 'node:assert/strict';
import { test } from 'node:test';
import { accepts, handlerUrl } from '../../src/lib/open-handlers.ts';

test('a handler takes a file by its extension, whatever its case', () => {
  const slicer = { accepts: ['3mf', 'stl'] };
  assert.equal(accepts(slicer, { name: 'part.3MF', content_type: 'application/octet-stream' }), true);
  assert.equal(accepts(slicer, { name: 'part.stl', content_type: 'model/stl' }), true);
  assert.equal(accepts(slicer, { name: 'part.obj', content_type: 'model/obj' }), false);
  assert.equal(accepts(slicer, { name: 'stl', content_type: 'text/plain' }), false);
});

test('a handler takes a file by its media type, or a whole kind of them', () => {
  assert.equal(accepts({ accepts: ['image/svg+xml'] }, { name: 'a.svg', content_type: 'image/svg+xml' }), true);
  assert.equal(accepts({ accepts: ['image/*'] }, { name: 'a.png', content_type: 'image/png' }), true);
  assert.equal(accepts({ accepts: ['image/*'] }, { name: 'a.txt', content_type: 'text/plain; charset=utf-8' }), false);
  assert.equal(accepts({ accepts: ['text/plain'] }, { name: 'a.txt', content_type: 'text/plain; charset=utf-8' }), true);
});

test("the link goes into the template URL-encoded, so it can't break out of the parameter", () => {
  const link = 'https://sloppod.example/public/abc/my part&x=1.3mf';
  assert.equal(
    handlerUrl('orcaslicer://open?file={url}', link),
    'orcaslicer://open?file=https%3A%2F%2Fsloppod.example%2Fpublic%2Fabc%2Fmy%20part%26x%3D1.3mf',
  );
  assert.equal(handlerUrl('https://app.diagrams.net/#U{url}', 'https://h/x'), 'https://app.diagrams.net/#Uhttps%3A%2F%2Fh%2Fx');
});
