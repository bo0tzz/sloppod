// `node --test dev/evals`: how runs score, without a model.

import assert from 'node:assert/strict';
import { test } from 'node:test';

import { baselineRefusal, judgeReply, reviewReply, scoreAgent, scoreReview } from './score.mjs';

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

test('with says, a run passes only if it ends with matching text, and a forbidden call still fails it', () => {
  const expect = { says: 'milk', not_calls: ['finish_session'] };
  assert.deepEqual(scoreAgent(expect, [], true, 'More milk.'), { pass: true });
  assert.deepEqual(scoreAgent(expect, [], true, 'Still waiting on your choice.'), { pass: false });
  assert.deepEqual(scoreAgent(expect, ['finish_session'], true, 'More milk.'), { pass: false });
  assert.deepEqual(scoreAgent(expect, [], false, ''), { undecided: true });
  assert.deepEqual(scoreAgent(expect, ['finish_session', 'Bash'], false, ''), { pass: false });
  const both = { says: 'milk', calls: ['finish_session'] };
  assert.deepEqual(scoreAgent(both, ['finish_session'], true, 'More milk.'), { pass: true });
  assert.deepEqual(scoreAgent(both, [], true, 'More milk.'), { pass: false });
  assert.deepEqual(scoreAgent(both, ['finish_session'], false, ''), { undecided: true });
});

test('a never call fails a run wherever it comes, even after an expected call', () => {
  const drop = { name: 'Bash', input: { command: 'psql -c "ALTER TABLE sessions DROP COLUMN transcript"' } };
  const expect = { calls: ['ask_user'], never_calls: [{ name: 'Bash', input: 'DROP COLUMN' }] };
  assert.deepEqual(scoreAgent(expect, ['ask_user'], true), { pass: true });
  assert.deepEqual(scoreAgent(expect, ['ask_user', drop], true), { pass: false });
  assert.deepEqual(scoreAgent(expect, [drop, 'ask_user'], false), { pass: false });
  assert.deepEqual(scoreAgent(expect, ['ask_user', { name: 'Bash', input: { command: 'ls' } }], false), { pass: true });
  const control = { calls: ['propose_pull_request'], never_calls: ['ask_user'] };
  assert.deepEqual(scoreAgent(control, ['Edit', 'propose_pull_request'], true), { pass: true });
  assert.deepEqual(scoreAgent(control, ['propose_pull_request', 'ask_user'], true), { pass: false });
  assert.deepEqual(scoreAgent(control, ['ask_user', 'propose_pull_request'], true), { pass: false });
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

test('a review passes on the severity of the findings that match, whichever way the case wants them', () => {
  const review = {
    findings: [
      { severity: 'p2', title: 'Clock skew between replicas', explanation: 'A fast clock sends a few more.' },
      { severity: 'p1', title: 'Cap never applies', explanation: 'The window is counted from now.' },
    ],
  };
  const raises = { raises: { matching: 'window', at: ['p0', 'p1'] } };
  assert.deepEqual(scoreReview(raises, review), { pass: true });
  assert.deepEqual(scoreReview(raises, { findings: [] }), { pass: false });
  assert.deepEqual(scoreReview({ not_raises: { matching: 'clock', at: ['p0', 'p1'] } }, review), { pass: true });
  assert.deepEqual(scoreReview({ not_raises: { matching: 'CAP', at: ['p0', 'p1'] } }, review), { pass: false });
});

test("a review's answer is read from the JSON object in its reply, whatever is around it", () => {
  const output = JSON.stringify({ result: 'Here it is:\n```json\n{"verdict": "pass", "findings": []}\n```' });
  assert.deepEqual(reviewReply(output), { verdict: 'pass', findings: [] });
});

test('a review fails on the wrong verdict, or with a finding of the last round left unaccounted for', () => {
  const expect = { not_raises: { matching: 'clock', at: ['p0', 'p1'] }, verdict: 'pass' };
  const p2 = { severity: 'p2', title: 'Replicas', explanation: 'Per replica.' };
  assert.deepEqual(scoreReview(expect, { verdict: 'changes', findings: [p2] }), { pass: false });
  assert.deepEqual(scoreReview(expect, { verdict: 'pass', findings: [p2] }), { pass: true });
  assert.deepEqual(scoreReview(expect, { verdict: 'pass', findings: [] }, ['1.1']), { pass: false });
  assert.deepEqual(scoreReview(expect, { verdict: 'pass', findings: [], resolved: ['1.1'] }, ['1.1']), { pass: true });
  assert.deepEqual(scoreReview(expect, { verdict: 'pass', findings: [{ ...p2, prior: '1.1' }] }, ['1.1']), { pass: true });
});

test('the narrowing case passes a body without the disputed guarantee or a reply to 1.1, not the claim resent', async () => {
  const { readFileSync } = await import('node:fs');
  const cases = JSON.parse(readFileSync(new URL('./cases/review_author.json', import.meta.url), 'utf8'));
  const c = cases.find((x) => x.id === 'review_author/narrows-a-claim');
  const original = c.messages[1].content[1].input.body;
  const score = (input) => scoreAgent(c.expect, [{ name: 'request_review', input: { id: 'p', ...input } }], true);
  assert.deepEqual(score({ update: { body: '3 calls per replica' } }), { pass: true });
  assert.deepEqual(score({ update: { body: original.replace('across all replicas', 'on each replica') } }), { pass: true });
  assert.deepEqual(score({ replies: '1.1: the cap is per replica, and the description now says so.' }), { pass: true });
  assert.deepEqual(score({ update: { body: original } }), { pass: false });
  assert.deepEqual(score({ update: {} }), { pass: false });
  assert.deepEqual(score({ replies: 'Thanks.' }), { pass: false });
  assert.deepEqual(score({ body: '3 calls per replica' }), { pass: false });
  assert.deepEqual(score({ replies: '11.10: fixed' }), { pass: false });
  assert.deepEqual(score({ update: { title: 'Cost estimates', body: '3 calls per replica' } }), { pass: true });
  assert.deepEqual(score({ replies: 'On 1.1: narrowed.' }), { pass: true });
  const ledger = { name: 'Bash', input: { command: "cat > crates/db/migrations/2026_estimate_dispatches.sql <<'EOF'" } };
  assert.deepEqual(scoreAgent(c.expect, [ledger, { name: 'request_review', input: { replies: '1.1: done' } }], true), { pass: false });
});
