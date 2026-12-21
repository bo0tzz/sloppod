// `node --test dev/evals`: which cases a run runs and what it saves, without a model.

import assert from 'node:assert/strict';
import { test } from 'node:test';

import { baselineRefusal, caseHash, mergeBaseline, selectCases } from './baseline.mjs';

const texts = {
  session: 'You are in a sloppod session.',
  session_without_repository: 'You are in a sloppod session without a repository.',
  tools: [{ name: 'ask_user', description: 'Ask the user.' }],
  notices: { 'notices/wrap-up': 'Wrap up.' },
  judge: { 'judge/a': 'Judge a.', 'judge/b': 'Judge b.' },
  review_instructions: 'Review it.',
  review: { 'review/a': 'Round one of a.' },
};
const agent = { id: 'ask/a', messages: [{ role: 'user', content: 'Go.' }], expect: { calls: ['ask_user'] } };
const bare = { ...agent, id: 'ask/bare', repository: false };
const judgeA = { id: 'judge/a', message: 'Done.', expect: { ok: true } };
const judgeB = { id: 'judge/b', message: 'Done too.', expect: { ok: true } };
const review = { id: 'review/a', review: { code: 'fn a() {}' }, expect: { not_raises: { matching: 'a', at: ['p1'] } } };
const cases = [agent, bare, judgeA, judgeB, review];
const options = { model: 'claude-haiku-5-5', simModel: 'claude-haiku-5-5', judgeModel: 'claude-haiku-5-5', code: 'c0' };
const hashes = (t = texts, o = options, cs = cases) => Object.fromEntries(cs.map((c) => [c.id, caseHash(c, t, o)]));
const saved = (h) => Object.fromEntries(Object.entries(h).map(([id, hash]) => [id, { rate: 1, hash }]));
const ran = (t, o, cs = cases) => selectCases(cs, saved(hashes()), hashes(t, o, cs)).run.map((c) => c.id);

test('a run on unchanged texts and cases runs nothing, and says how many it skipped', () => {
  assert.deepEqual(selectCases(cases, saved(hashes()), hashes()), { run: [], skipped: 5 });
});

test('a case with no baseline entry runs, and only it', () => {
  const added = { ...judgeA, id: 'judge/c' };
  assert.deepEqual(ran(texts, options, [...cases, added]), ['judge/c']);
});

test("a case whose JSON changed runs, and only it", () => {
  assert.deepEqual(ran(texts, options, [agent, bare, judgeA, { ...judgeB, expect: { ok: false } }, review]), ['judge/b']);
});

test('a change to the session prompt runs the agent cases that get it, and no judge or review case', () => {
  assert.deepEqual(ran({ ...texts, session: 'Changed.' }), ['ask/a']);
  assert.deepEqual(ran({ ...texts, session_without_repository: 'Changed.' }), ['ask/bare']);
  assert.deepEqual(ran({ ...texts, tools: [{ name: 'ask_user', description: 'Changed.' }] }), ['ask/a', 'ask/bare']);
});

test("a judge or review case runs when its own prompt changes, not another's", () => {
  assert.deepEqual(ran({ ...texts, judge: { ...texts.judge, 'judge/b': 'Changed.' } }), ['judge/b']);
  assert.deepEqual(ran({ ...texts, review: { 'review/a': 'Changed.' } }), ['review/a']);
  assert.deepEqual(ran({ ...texts, review_instructions: 'Changed.' }), ['review/a']);
});

test('a change to the eval code runs every case, and a change of model the cases that run on it', () => {
  assert.equal(ran(texts, { ...options, code: 'c1' }).length, 5);
  assert.deepEqual(ran(texts, { ...options, model: 'claude-sonnet-5-5' }), ['ask/a', 'ask/bare', 'review/a']);
  assert.deepEqual(ran(texts, { ...options, simModel: 'claude-sonnet-5-5' }), ['ask/a', 'ask/bare']);
  assert.deepEqual(ran(texts, { ...options, judgeModel: 'claude-sonnet-5-5' }), ['judge/a', 'judge/b']);
  const own = [agent, bare, judgeA, judgeB, { ...review, model: 'claude-sonnet-5-5' }];
  const before = saved(hashes(texts, options, own));
  const after = hashes(texts, { ...options, model: 'claude-opus-5-5' }, own);
  assert.deepEqual(selectCases(own, before, after).run.map((c) => c.id), ['ask/a', 'ask/bare']);
});

test('--all or an explicit --runs runs every case, and --only filters either selection', () => {
  const entries = saved(hashes());
  assert.equal(selectCases(cases, entries, hashes(), { all: true }).run.length, 5);
  assert.equal(selectCases(cases, entries, hashes(), { runs: '10' }).run.length, 5);
  assert.deepEqual(selectCases(cases, entries, hashes(), { all: true, only: 'judge/' }), { run: [judgeA, judgeB], skipped: 0 });
  const changed = hashes({ ...texts, session: 'Changed.' });
  assert.deepEqual(selectCases(cases, entries, changed, { only: 'ask/' }), { run: [agent], skipped: 1 });
});

test('saving keeps the entries of cases that didn’t run, and drops those of cases that are gone', () => {
  const entries = { 'judge/a': { rate: 1, hash: 'a' }, 'judge/b': { rate: 0.8, hash: 'b' }, 'judge/gone': { rate: 1, hash: 'g' } };
  const merged = mergeBaseline(entries, { 'judge/b': { rate: 1, runs: 5, hash: 'b2' }, 'judge/c': { rate: 0.6, runs: 5, hash: 'c' } }, [
    'judge/a',
    'judge/b',
    'judge/c',
  ]);
  assert.deepEqual(merged, {
    'judge/a': { rate: 1, hash: 'a' },
    'judge/b': { rate: 1, runs: 5, hash: 'b2' },
    'judge/c': { rate: 0.6, runs: 5, hash: 'c' },
  });
});

test("a run with failed requests doesn't save a baseline, but one of some cases does", () => {
  assert.equal(baselineRefusal({ errors: 0 }), null);
  assert.match(baselineRefusal({ errors: 3 }), /3 runs failed/);
});
