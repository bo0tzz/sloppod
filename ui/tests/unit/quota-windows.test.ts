// Unit tests of naming usage windows (src/lib/quota-windows.ts), run in Node: `npm run test:unit`.
import assert from 'node:assert/strict';
import { test } from 'node:test';
import { windowHelp, windowLabel, windowLength } from '../../src/lib/quota-windows.ts';

test('a window is named by what it limits', () => {
  assert.equal(windowLabel('five_hour'), '5-hour');
  assert.equal(windowLabel('seven_day'), 'Week');
  assert.equal(windowLabel('seven_day_overage_included'), 'Fable week');
  assert.equal(windowLabel('seven_day_opus'), 'Opus week');
  assert.equal(windowLabel('seven_day_sonnet'), 'Sonnet week');
  assert.equal(windowLabel('overage'), 'Usage credits');
  assert.equal(windowLabel('1_day'), 'Day');
  assert.equal(windowLabel('2_hour'), '2 hours');
});

test('a window it does not know reads as its name, a weekly one as a week of its own', () => {
  assert.equal(windowLabel('seven_day_oauth_apps'), 'oauth apps week');
  assert.equal(windowLabel('some_new_limit'), 'some new limit');
  assert.equal(windowHelp('seven_day'), undefined);
  assert.match(windowHelp('seven_day_overage_included')!, /other models keep working/);
});

test('windows sort shortest first, the account-wide week before one model’s, a name it doesn’t know, usage credits last', () => {
  const names = ['overage', 'seven_day_overage_included', 'some_new_limit', 'seven_day', 'five_hour', '1_day'];
  assert.deepEqual(
    names.sort((a, b) => windowLength(a) - windowLength(b) || 0),
    ['five_hour', '1_day', 'seven_day', 'seven_day_overage_included', 'some_new_limit', 'overage'],
  );
});
