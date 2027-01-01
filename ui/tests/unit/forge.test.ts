// Unit tests of links to repositories on GitHub and other forges (src/lib/forge.ts), run in Node: `npm run test:unit`.
import assert from 'node:assert/strict';
import { test } from 'node:test';
import { accessTokensUrl, branchUrl, forgeHost, forgeName, issueUrl, numberedUrl, pullUrl, repoUrl, treeUrl } from '../../src/lib/forge.ts';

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

test('a name says which forge its repository is on', () => {
  assert.equal(forgeHost('o/r'), null);
  assert.equal(forgeHost('git.example.com/o/r'), 'git.example.com');
  assert.equal(forgeName('o/r'), 'GitHub');
  assert.equal(forgeName('git.example.com/o/r'), 'Forgejo');
});

test("a directory's files at a commit are on its repository's forge", () => {
  assert.equal(treeUrl('o/r', 'abc123', 'skills/my skill'), 'https://github.com/o/r/tree/abc123/skills/my%20skill');
  assert.equal(treeUrl('o/r', 'abc123', ''), 'https://github.com/o/r/tree/abc123');
  assert.equal(treeUrl('git.example.com/o/r', 'abc123', 'skills'), 'https://git.example.com/o/r/src/commit/abc123/skills');
});

test('access tokens are made on the Forgejo at an address, once it is one', () => {
  const page = 'https://git.example.com/user/settings/applications';
  assert.equal(accessTokensUrl('https://git.example.com'), page);
  assert.equal(accessTokensUrl(' https://git.example.com/some/repo?x=1 '), page);
  for (const address of ['', 'git.example.com', 'https://', 'https://git', 'http://git.example.com', 'https://git.example.com:3000', 'javascript://git.example.com/%0aalert(1)'])
    assert.equal(accessTokensUrl(address), null, address);
});
