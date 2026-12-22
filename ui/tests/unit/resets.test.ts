// Unit tests of using a login's resets (src/lib/resets.ts), run in Node: `npm run test:unit`.
import assert from 'node:assert/strict';
import { test } from 'node:test';
import type { BankedReset, Quota } from '../../src/lib/api.ts';
import { outcomeMessage, resetAllowed, resetToUse } from '../../src/lib/resets.ts';

const now = Date.parse('2030-01-10T00:00:00Z');

function reset(id: string, expires_at: string | null, clears: string[] | null = null): BankedReset {
  return { id, kind: 'codex_rate_limits', label: null, count: 1, expires_at, clears, usable_now: null, use_requires_limit: null };
}

function quota(windows: [string, number | null, string?][]): Quota {
  return {
    credential_id: 'c',
    kind: 'chatgpt',
    name: 'n',
    limited: false,
    resets_at: null,
    observed_at: '2030-01-10T00:00:00Z',
    windows: windows.map(([window, utilization, status]) => ({ window, utilization, resets_at: null, status: (status ?? 'allowed') as never })),
  };
}

test('the first reset to expire is used, one that never expires last, an expired one never', () => {
  const banked = {
    count: 3,
    observed_at: '',
    resets: [reset('never', null), reset('gone', '2030-01-01T00:00:00Z'), reset('later', '2030-02-01T00:00:00Z'), reset('first', '2030-01-17T00:00:00Z')],
  };
  assert.equal(resetToUse(banked, now)?.id, 'first');
  assert.equal(resetToUse({ count: 1, observed_at: '', resets: [reset('never', null)] }, now)?.id, 'never');
  assert.equal(resetToUse({ count: 1, observed_at: '', resets: [] }, now), undefined);
});

test('a reset is allowed once a window it refills has less than 80% left', () => {
  const far = reset('r', '2030-02-01T00:00:00Z', ['five_hour']);
  assert.equal(resetAllowed(quota([['five_hour', 0.2]]), far, now), false);
  assert.equal(resetAllowed(quota([['five_hour', 0.21]]), far, now), true);
  // Only the windows it refills count.
  assert.equal(
    resetAllowed(
      quota([
        ['five_hour', 0.1],
        ['seven_day', 0.9],
      ]),
      far,
      now,
    ),
    false,
  );
  assert.equal(
    resetAllowed(
      quota([
        ['five_hour', 0.1],
        ['seven_day', 0.9],
      ]),
      reset('r', null),
      now,
    ),
    true,
  );
  // A window at its limit without a figure counts as used up; one unknown leaves it to ChatGPT.
  assert.equal(resetAllowed(quota([['five_hour', null, 'rejected']]), far, now), true);
  assert.equal(resetAllowed(quota([['five_hour', null]]), far, now), true);
  assert.equal(resetAllowed(quota([]), far, now), true);
});

test("in a reset's last 48 hours any use allows it", () => {
  const soon = reset('r', '2030-01-11T12:00:00Z', ['five_hour']);
  assert.equal(resetAllowed(quota([['five_hour', 0.05]]), soon, now), true);
  assert.equal(resetAllowed(quota([['five_hour', 0]]), soon, now), false);
  assert.equal(resetAllowed(quota([['five_hour', 0.05]]), reset('r', '2030-01-12T00:00:01Z', ['five_hour']), now), false);
});

test('each outcome is told', () => {
  assert.deepEqual(outcomeMessage('reset', 2), { ok: true, text: 'Reset used: 2 windows refilled.' });
  assert.equal(outcomeMessage('already_redeemed', 0).ok, true);
  assert.match(outcomeMessage('nothing_to_reset', 0).text, /less than 80% left/);
  assert.match(outcomeMessage('no_credit', 0).text, /no such reset/);
});
