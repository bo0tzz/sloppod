// Unit tests of the repositories the user's tokens reach (src/lib/repos.ts), run in Node: `npm run test:unit`.
import assert from 'node:assert/strict';
import { test } from 'node:test';
import type { Credential } from '../../src/lib/api.ts';
import { attribution, boardHref, namePlaceholder, reachedAs, reachedByDefault, throughApp, tokenChoices, typedNames } from '../../src/lib/repos.ts';

const credential = (id: string, kind: Credential['kind'], config: Record<string, unknown>): Credential => ({
  id,
  kind,
  name: `${id} name`,
  config,
  default: false,
  created_at: '2026-12-28T00:00:00Z',
});
const forgejo = (id: string, account: 'bot' | 'personal', more = false) =>
  credential(id, 'forgejo', {
    host: 'git.example.com',
    account,
    login: id,
    repositories: ['git.example.com/Forge/Tools', 'git.example.com/forge/docs'],
    writable: ['git.example.com/Forge/Tools'],
    more_repositories: more,
  });
const github = (id: string, more = false) =>
  credential(id, 'github-user', { login: id, expires_at: null, repositories: ['o/r'], more_repositories: more });
const choice = (from: Credential) => tokenChoices([from])[0];

test("the user's tokens say which forge they're for and whose they are, and other credentials aren't offered", () => {
  const offered = tokenChoices([forgejo('robot', 'bot'), credential('c', 'claude', {}), github('sam'), forgejo('me', 'personal')]);
  assert.deepEqual(
    offered.map((token) => token.label),
    ['sam (sam name)', 'robot @ git.example.com (bot, robot name)', 'me @ git.example.com (personal, me name)'],
  );
  assert.deepEqual(offered.map(attribution), [
    'What the session pushes there is attributed to that person.',
    'What the session pushes there is attributed to that bot.',
    'What the session pushes there is attributed to that person.',
  ]);
  assert.deepEqual(offered.map(namePlaceholder), ['owner/name', 'git.example.com/owner/name', 'git.example.com/owner/name']);
});

test('a token reaches a repository as it spells it', () => {
  assert.equal(reachedAs(choice(forgejo('robot', 'bot')), 'git.example.com/forge/tools'), 'git.example.com/Forge/Tools');
  assert.equal(reachedAs(choice(forgejo('robot', 'bot')), 'git.example.com/forge/other'), null);
});

test('one that reaches more than it lists does so only on its own forge', () => {
  const [bot, person] = [choice(forgejo('robot', 'bot', true)), choice(github('sam', true))];
  assert.equal(reachedAs(bot, 'git.example.com/forge/other'), 'git.example.com/forge/other');
  assert.equal(reachedAs(bot, 'Git.Example.com/forge/other'), 'Git.Example.com/forge/other');
  assert.equal(reachedAs(bot, 'o/r'), null);
  assert.equal(reachedAs(bot, 'git.example.org/forge/other'), null);
  assert.equal(reachedAs(bot, 'git.example.com.evil.org/forge/other'), null);
  assert.equal(reachedAs(person, 'someone/else'), 'someone/else');
  assert.equal(reachedAs(person, 'git.example.com/forge/tools'), null);
});

test("a name being typed isn't taken for one on another forge", () => {
  const bot = choice(forgejo('robot', 'bot', true));
  for (const typed of ['git.ex', 'git.example.com', 'git.example.com/for']) assert.equal(reachedAs(bot, typed), typed);
});

test('a repository is reached by default through the App or as a bot, never as a person', () => {
  const tokens = tokenChoices([forgejo('me', 'personal'), forgejo('robot', 'bot'), github('sam')]);
  assert.deepEqual(reachedByDefault(['git.example.com/forge/tools'], ['a/b'], tokens), {
    repo: 'git.example.com/Forge/Tools',
    credential: 'robot',
  });
  assert.deepEqual(reachedByDefault(['o/r', 'A/B'], ['a/b'], tokens), { repo: 'a/b' });
  assert.equal(reachedByDefault(['o/r'], ['a/b'], tokens), null);
  // Only where the bot can push, as the runtime has it.
  assert.equal(reachedByDefault(['git.example.com/forge/docs'], [], tokens), null);
  assert.equal(reachedByDefault(['git.example.com/forge/tools'], [], tokenChoices([forgejo('me', 'personal')])), null);
});

test("the App isn't offered what a bot reaches", () => {
  assert.deepEqual(throughApp(['o/r', 'git.example.com/o/r']), ['o/r']);
});

test('typed repositories are told apart by lines, commas or spaces', () => {
  assert.deepEqual(typedNames(' o/r\n\ngit.example.com/o/r, a/b c/d\n'), ['o/r', 'git.example.com/o/r', 'a/b', 'c/d']);
  assert.deepEqual(typedNames('  '), []);
});

test("a repository's board is at its whole name", () => {
  assert.equal(boardHref('o/r'), '/repos/o/r');
  assert.equal(boardHref('git.example.com/o/r'), '/repos/git.example.com/o/r');
});
