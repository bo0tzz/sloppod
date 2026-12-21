// Unit tests of trying requests again (src/lib/retry.ts), run in Node: `npm run test:unit`.
import assert from 'node:assert/strict';
import { test } from 'node:test';
import { fetchRetrying, idempotent, retryAfterMs, retrying, unavailableRpc } from '../../src/lib/retry.ts';

type Answer = Response | Error;

/** A fetch that gives `answers` in turn, and the waits it was asked for. */
function scripted(...answers: Answer[]) {
  const calls: string[] = [];
  const waits: number[] = [];
  const fetcher = async (input: string, init?: RequestInit) => {
    calls.push(`${init?.method ?? 'GET'} ${input}`);
    const answer = answers.shift();
    if (!answer) throw new Error('no more answers');
    if (answer instanceof Error) throw answer;
    return answer;
  };
  const sleep = async (ms: number) => {
    waits.push(ms);
  };
  return { calls, waits, fetcher, sleep };
}

const unavailable = (headers: Record<string, string> = {}) =>
  new Response(JSON.stringify({ error: { code: 'unavailable', message: "the runtime replica that owns the session can't be reached; try again" } }), {
    status: 503,
    headers: { 'content-type': 'application/json', ...headers },
  });
const ok = () => new Response('{"ok":true}', { status: 200 });

test('a GET that fails with 503 is tried again, and its success is the answer', async () => {
  const { calls, waits, fetcher, sleep } = scripted(unavailable(), ok());
  const response = await fetchRetrying(fetcher, '/api/v1/sessions', { method: 'GET' }, { repeatable: idempotent('GET'), sleep });
  assert.equal(response.status, 200);
  assert.deepEqual(await response.json(), { ok: true });
  assert.equal(calls.length, 2);
  assert.deepEqual(waits, [250]);
});

test('502 and 504 from a proxy, and a dropped connection, are tried again with a growing wait', async () => {
  const { calls, waits, fetcher, sleep } = scripted(new Response('bad gateway', { status: 502 }), new TypeError('Failed to fetch'), new Response('', { status: 504 }), ok());
  const response = await fetchRetrying(fetcher, '/api/v1/sessions', { method: 'GET' }, { repeatable: true, sleep });
  assert.equal(response.status, 200);
  assert.equal(calls.length, 4);
  assert.deepEqual(waits, [250, 1_000, 2_000]);
});

test('a POST is sent once, whatever it fails with', async () => {
  for (const failure of [unavailable(), new Response('', { status: 502 }), new Response('', { status: 504 })]) {
    const { calls, waits, fetcher, sleep } = scripted(failure, ok());
    const response = await fetchRetrying(fetcher, '/api/v1/sessions', { method: 'POST' }, { repeatable: idempotent('POST'), sleep });
    assert.equal(response.status, failure.status);
    assert.equal(calls.length, 1);
    assert.deepEqual(waits, []);
  }
  const { calls, fetcher, sleep } = scripted(new TypeError('Failed to fetch'), ok());
  await assert.rejects(fetchRetrying(fetcher, '/api/v1/sessions', { method: 'POST' }, { repeatable: false, sleep }), TypeError);
  assert.equal(calls.length, 1);
});

test('only idempotent methods are repeatable by default', () => {
  for (const method of ['GET', 'HEAD', 'PUT', 'DELETE', 'get']) assert.ok(idempotent(method), method);
  for (const method of ['POST', 'PATCH']) assert.ok(!idempotent(method), method);
});

test('retry-after is waited out, in seconds or as a date', async () => {
  const { waits, fetcher, sleep } = scripted(unavailable({ 'retry-after': '3' }), ok());
  const response = await fetchRetrying(fetcher, '/api/v1/sessions', { method: 'GET' }, { repeatable: true, sleep });
  assert.equal(response.status, 200);
  assert.deepEqual(waits, [3_000]);

  const now = Date.parse('2026-12-21T12:00:00Z');
  assert.equal(retryAfterMs('Mon, 21 Dec 2026 12:00:05 GMT', now), 5_000);
  assert.equal(retryAfterMs('Mon, 21 Dec 2026 11:59:00 GMT', now), 0);
  assert.equal(retryAfterMs('soon', now), undefined);
  assert.equal(retryAfterMs(null, now), undefined);
});

test('a retry-after too long to wait out shows the error at once', async () => {
  const { calls, waits, fetcher, sleep } = scripted(unavailable({ 'retry-after': '60' }), ok());
  const response = await fetchRetrying(fetcher, '/api/v1/sessions', { method: 'GET' }, { repeatable: true, sleep });
  assert.equal(response.status, 503);
  assert.equal(calls.length, 1);
  assert.deepEqual(waits, []);
});

test('the error is the answer after the last try', async () => {
  const { calls, waits, fetcher, sleep } = scripted(unavailable(), unavailable(), unavailable(), unavailable(), ok());
  const response = await fetchRetrying(fetcher, '/api/v1/sessions', { method: 'GET' }, { repeatable: true, sleep });
  assert.equal(response.status, 503);
  assert.equal((await response.json()).error.code, 'unavailable');
  assert.equal(calls.length, 4);
  assert.deepEqual(waits, [250, 1_000, 2_000]);

  const dropped = scripted(new TypeError('a'), new TypeError('b'), new TypeError('c'), new TypeError('d'));
  await assert.rejects(fetchRetrying(dropped.fetcher, '/x', { method: 'GET' }, { repeatable: true, sleep: dropped.sleep }), { message: 'd' });
  assert.equal(dropped.calls.length, 4);
});

test("the runtime's own 502 (upstream) and other errors aren't tried again", async () => {
  const upstream = new Response(JSON.stringify({ error: { code: 'upstream', message: 'GitHub refused' } }), { status: 502 });
  for (const failure of [upstream, new Response('', { status: 500 }), new Response('', { status: 404 })]) {
    const { calls, fetcher, sleep } = scripted(failure, ok());
    const response = await fetchRetrying(fetcher, '/x', { method: 'GET' }, { repeatable: true, sleep });
    assert.equal(response.status, failure.status);
    assert.equal(calls.length, 1);
  }
});

test('an aborted request is not tried again', async () => {
  const controller = new AbortController();
  controller.abort();
  const { calls, fetcher, sleep } = scripted(new DOMException('aborted', 'AbortError'), ok());
  await assert.rejects(fetchRetrying(fetcher, '/x', { method: 'GET', signal: controller.signal }, { repeatable: true, sleep }));
  assert.equal(calls.length, 1);
});

test('a repeatable call over /acp is tried again while it fails unavailable, and its last error surfaces', async () => {
  const waits: number[] = [];
  const sleep = async (ms: number) => void waits.push(ms);
  let tries = 0;
  const result = await retrying(
    async () => {
      if (++tries < 3) throw Object.assign(new Error('dropped'), { transient: true });
      return 'page';
    },
    (error) => (error as { transient?: boolean }).transient === true,
    { sleep },
  );
  assert.equal(result, 'page');
  assert.deepEqual(waits, [250, 1_000]);

  tries = 0;
  await assert.rejects(
    retrying(
      async () => {
        tries++;
        throw Object.assign(new Error(`try ${tries}`), { transient: true });
      },
      () => true,
      { sleep },
    ),
    { message: 'try 4' },
  );
  tries = 0;
  await assert.rejects(retrying(async () => { tries++; throw new Error('conflict'); }, () => false, { sleep }), { message: 'conflict' });
  assert.equal(tries, 1);
});

test("what over /acp counts as unavailable: the runtime's code, or its name in data", () => {
  assert.ok(unavailableRpc({ code: -32006, message: 'the link dropped' }));
  assert.ok(unavailableRpc({ code: -32000, message: 'x', data: { code: 'unavailable' } }));
  assert.ok(!unavailableRpc({ code: -32004, data: { code: 'conflict' } }));
  assert.ok(!unavailableRpc(new Error('Not connected')));
  assert.ok(!unavailableRpc(undefined));
});
