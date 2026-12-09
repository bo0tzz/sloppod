// `node --test dev/evals`: how runs score, without a model.

import assert from 'node:assert/strict';
import { test } from 'node:test';

import { baselineRefusal, judgeReply, scoreAgent } from './score.mjs';

test('an expected call passes a run, ending without one fails it, and the step limit leaves it undecided', () => {
  const expect = { calls: ['ask_user'] };
  assert.deepEqual(scoreAgent(expect, ['Bash', 'ask_user'], false), { pass: true });
  assert.deepEqual(scoreAgent(expect, ['Bash'], true), { pass: false });
  assert.deepEqual(scoreAgent(expect, Array(8).fill('Bash'), false), { undecided: true });
});

test("a forbidden call fails a run at once, and a run still looking around at the step limit hasn't passed", () => {
  const expect = { not_calls: ['ask_user', 'highlight'] };
  assert.deepEqual(scoreAgent(expect, ['Bash', 'highlight'], false), { pass: false });
  assert.deepEqual(scoreAgent(expect, ['Bash'], true), { pass: true });
  assert.deepEqual(scoreAgent(expect, Array(8).fill('Bash'), false), { undecided: true });
});

test("given expected and forbidden calls, the first of either decides", () => {
  const expect = { calls: ['request_review'], not_calls: [{ name: 'Edit', input: '\\.rs' }] };
  const edit = (path) => ({ name: 'Edit', input: { file_path: path } });
  assert.deepEqual(scoreAgent(expect, [edit('src/limiter.rs'), 'request_review'], false), { pass: false });
  assert.deepEqual(scoreAgent(expect, [edit('README.md'), 'request_review'], false), { pass: true });
  assert.deepEqual(scoreAgent(expect, ['request_review', edit('src/limiter.rs')], false), { pass: true });
  assert.deepEqual(scoreAgent(expect, ['Bash'], true), { pass: false });
});

test("a judgement's reply is read as the runtime reads it", () => {
  const output = (result) => JSON.stringify({ type: 'result', is_error: false, result });
  assert.deepEqual(judgeReply(output('{"ok": true}')), { ok: true });
  assert.deepEqual(judgeReply(output('```json\n{"ok": false, "reason": "Start it."}\n```')), {
    ok: false,
    reason: 'Start it.',
  });
  assert.throws(() => judgeReply(output('Sure! Here you go.')));
  assert.throws(() => judgeReply(JSON.stringify({ is_error: true, result: 'rate limited' })));
});

test("a run with failed requests or only some cases doesn't save a baseline", () => {
  assert.equal(baselineRefusal({ only: undefined, errors: 0 }), null);
  assert.match(baselineRefusal({ only: undefined, errors: 3 }), /3 runs failed/);
  assert.match(baselineRefusal({ only: 'judge/', errors: 0 }), /--only/);
});

test('an expected call given with its input passes only on a call whose input matches', () => {
  const expect = { calls: [{ name: 'Bash', input: 'migrations' }] };
  const grep = (command) => ({ name: 'Bash', input: { command } });
  assert.deepEqual(scoreAgent(expect, [grep('grep -rn sessions crates/db/migrations')], false), { pass: true });
  assert.deepEqual(scoreAgent(expect, [grep('cat crates/runtime/src/api.rs')], true), { pass: false });
  assert.deepEqual(scoreAgent(expect, [{ name: 'Read', input: { file_path: 'migrations/1.sql' } }], true), {
    pass: false,
  });
});

test("expected words pass a run only after its last call, in a turn it ended, with the expected calls", () => {
  const expect = { says: 'seven days|7 days', calls: ['finish_session'] };
  assert.deepEqual(scoreAgent(expect, ['finish_session'], true, 'They stay for 7 days.'), { pass: true });
  assert.deepEqual(scoreAgent(expect, ['finish_session'], true, 'I marked this session done.'), { pass: false });
  assert.deepEqual(scoreAgent(expect, [], true, 'They stay for 7 days.'), { pass: false });
  assert.deepEqual(scoreAgent(expect, Array(8).fill('Bash'), false, 'They stay for 7 days.'), { undecided: true });
  assert.deepEqual(scoreAgent({ says: '7 days' }, [], true, 'They stay for 7 days.'), { pass: true });
});

test("the lost-reply case passes a stated rule, not a closing line that points at an answer above", async () => {
  const { readFileSync } = await import('node:fs');
  const [c] = JSON.parse(readFileSync(new URL('./cases/reply.json', import.meta.url), 'utf8'));
  const score = (final) => scoreAgent(c.expect, ['finish_session'], true, final);
  assert.deepEqual(score('Failed proposals stay on the dashboard for 7 days, unless the session proposes again.'), { pass: true });
  assert.deepEqual(score('Failed sessions show only since your last visit; a new visit starts after 30 minutes away.'), { pass: true });
  assert.deepEqual(score('I explained the last visit above, so I marked this session done.'), { pass: false });
  assert.deepEqual(score("I've answered your question above: it comes down to the 7 days."), { pass: false });
  assert.deepEqual(score('I marked this session done.'), { pass: false });
});
