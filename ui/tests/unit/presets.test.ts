// Unit tests of filling the new-session page from a preset (src/lib/presets.ts), run in Node: `npm run test:unit`.
import assert from 'node:assert/strict';
import { test } from 'node:test';
import { fillTemplate, firstMessage, pageGrants, parseTags } from '../../src/lib/presets.ts';

test("a preset's grants are sorted into the page's repositories, built-ins, own capabilities and graphs", () => {
  const page = pageGrants(
    [
      { capability: 'repo', params: { repo: 'immich-app/immich' }, credential: 'tok' },
      { capability: 'repo', params: { repo: 'bo0tzz/sloppod', branches: 'named' } },
      { capability: 'web:read' },
      { capability: 'loopdedupe', params: { offered: 'source/loopdedupe' } },
      { capability: 'work', params: { graph: 'g1', level: 'plan' } },
      { capability: 'work', params: { graph: 'g2' } },
    ],
    ['github', 'web:read', 'history'],
  );
  assert.deepEqual(page.repos, [
    { repo: 'immich-app/immich', credential: 'tok', named: false },
    { repo: 'bo0tzz/sloppod', credential: null, named: true },
  ]);
  assert.deepEqual(page.builtIns, ['web:read']);
  assert.deepEqual(page.own, ['loopdedupe']);
  assert.deepEqual(page.graphs, [
    { id: 'g1', level: 'plan' },
    { id: 'g2', level: 'track' },
  ]);
});

test('the text given goes where the template says, or nothing does', () => {
  assert.equal(fillTemplate('Triage {text}\n', 'https://github.com/o/r/issues/1'), 'Triage https://github.com/o/r/issues/1');
  assert.equal(fillTemplate('Triage {text}'), 'Triage');
  assert.equal(fillTemplate('{text} and {text}', 'x'), 'x and x');
});

test('tags are typed separated by commas, each kept once', () => {
  assert.deepEqual(parseTags(' immich, Triage ,, immich ,triage'), ['immich', 'Triage']);
  assert.deepEqual(parseTags(''), []);
});

test('picking a preset keeps the draft already written', () => {
  assert.equal(firstMessage('Triage {text}', ' https://x/1 '), 'Triage https://x/1');
  assert.equal(firstMessage('Review the open PRs', 'only the small ones'), 'Review the open PRs\n\nonly the small ones');
  assert.equal(firstMessage('Review the open PRs', ''), 'Review the open PRs');
  assert.equal(firstMessage('', 'mine'), 'mine');
});

test('the text goes in as written, dollar signs and all', () => {
  assert.equal(fillTemplate('Explain {text}', "shell's $$ and $& and $1"), "Explain shell's $$ and $& and $1");
});
