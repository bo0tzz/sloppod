// Unit tests of links to repositories on GitHub and other forges (src/lib/forge.ts), run in Node: `npm run test:unit`.
import assert from 'node:assert/strict';
import { test } from 'node:test';
import { branchUrl, issueUrl, numberedUrl, pullUrl, repoUrl } from '../../src/lib/forge.ts';

test('a repository without a host is on GitHub', () => {
  assert.equal(repoUrl('o/r'), 'https://github.com/o/r');
  assert.equal(issueUrl('o/r', 7), 'https://github.com/o/r/issues/7');
  assert.equal(pullUrl('o/r', 7), 'https://github.com/o/r/pull/7');
  assert.equal(branchUrl('o/r', 'feat/a#b'), 'https://github.com/o/r/tree/feat/a%23b');
});

test('one with a host is on the Forgejo there', () => {
  assert.equal(repoUrl('git.example.com/o/r'), 'https://git.example.com/o/r');
  assert.equal(issueUrl('git.example.com/o/r', 7), 'https://git.example.com/o/r/issues/7');
  assert.equal(pullUrl('git.example.com/o/r', 7), 'https://git.example.com/o/r/pulls/7');
  assert.equal(branchUrl('git.example.com/o/r', 'feat/a'), 'https://git.example.com/o/r/src/branch/feat/a');
});

test("a work item's target is on the forge it names", () => {
  assert.equal(numberedUrl('o/r#7', 'issue'), 'https://github.com/o/r/issues/7');
  assert.equal(numberedUrl('o/r#7', 'pull_request'), 'https://github.com/o/r/pull/7');
  assert.equal(numberedUrl('git.example.com/o/r#7', 'pull_request'), 'https://git.example.com/o/r/pulls/7');
  assert.equal(numberedUrl('https://x/o/r#7', 'issue'), null);
  assert.equal(numberedUrl('o/r', 'issue'), null);
});
