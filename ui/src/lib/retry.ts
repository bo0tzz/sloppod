/**
 * Trying a request again when it failed for a moment, as while a rolling deploy hands a session from one runtime
 * replica to another (ADR 38): a `502`, `503` or `504`, or a connection that dropped. Only a request that's safe to
 * repeat is tried again (docs/api.md, "Errors"): one that may have been carried out the first time could be twice.
 *
 * Plain TypeScript with nothing of the app's, so its tests run in Node (`npm run test:unit`).
 */

/** How long to wait before each try after the first: three more tries, within about three seconds. */
export const RETRY_DELAYS_MS = [250, 1_000, 2_000];

/** A `retry-after` longer than this isn't waited out: the error shows, rather than the page hanging. */
export const MAX_RETRY_AFTER_MS = 10_000;

const TRANSIENT = new Set([502, 503, 504]);

/** HTTP's idempotent methods, which the API keeps idempotent: repeating one does no more than doing it once. */
const IDEMPOTENT = new Set(['GET', 'HEAD', 'OPTIONS', 'PUT', 'DELETE']);

export function idempotent(method: string): boolean {
  return IDEMPOTENT.has(method.toUpperCase());
}

/** A `retry-after` header's wait in milliseconds, given as seconds or as a date; undefined for none or nonsense. */
export function retryAfterMs(value: string | null, now = Date.now()): number | undefined {
  if (value === null) return undefined;
  const trimmed = value.trim();
  if (/^\d+$/.test(trimmed)) return Number(trimmed) * 1_000;
  const date = Date.parse(trimmed);
  return Number.isNaN(date) ? undefined : Math.max(0, date - now);
}

export type RetryOptions = {
  /** Whether the request is safe to repeat; one that isn't is sent once. */
  repeatable: boolean;
  signal?: AbortSignal | null;
  delays?: readonly number[];
  sleep?: (ms: number, signal?: AbortSignal | null) => Promise<void>;
};

function sleep(ms: number, signal?: AbortSignal | null): Promise<void> {
  return new Promise((resolve, reject) => {
    if (signal?.aborted) return reject(signal.reason);
    const timer = setTimeout(done, ms);
    function done() {
      signal?.removeEventListener('abort', aborted);
      resolve();
    }
    function aborted() {
      clearTimeout(timer);
      reject(signal!.reason);
    }
    signal?.addEventListener('abort', aborted, { once: true });
  });
}

/** A `502` the runtime gave itself (`upstream`): something it depends on failed or refused, which isn't a handoff. */
async function upstream(response: Response): Promise<boolean> {
  if (response.status !== 502) return false;
  try {
    const { error } = await response.clone().json();
    return error?.code === 'upstream';
  } catch {
    return false;
  }
}

/**
 * `fetch`, tried again on a `502`, `503` or `504` or a network error while the request is repeatable, waiting out the
 * answer's `retry-after` where it gives one. After the last try its answer (or error) is the caller's.
 */
export async function fetchRetrying(
  fetcher: (input: string, init?: RequestInit) => Promise<Response>,
  input: string,
  init: RequestInit,
  options: RetryOptions,
): Promise<Response> {
  const delays = options.delays ?? RETRY_DELAYS_MS;
  const wait = options.sleep ?? sleep;
  const signal = options.signal ?? init.signal;
  for (let attempt = 0; ; attempt++) {
    const last = !options.repeatable || attempt >= delays.length;
    let response: Response;
    try {
      response = await fetcher(input, init);
    } catch (error) {
      if (last || signal?.aborted) throw error;
      await wait(delays[attempt], signal);
      continue;
    }
    if (last || !TRANSIENT.has(response.status) || (await upstream(response))) return response;
    const after = retryAfterMs(response.headers.get('retry-after'));
    if (after !== undefined && after > MAX_RETRY_AFTER_MS) return response;
    await response.body?.cancel().catch(() => {});
    await wait(after ?? delays[attempt], signal);
  }
}

/**
 * A call tried again while `transient` says its failure was for a moment, for calls that are safe to repeat (such as
 * a JSON-RPC read over `/acp` that failed `unavailable`).
 */
export async function retrying<T>(
  call: () => Promise<T>,
  transient: (error: unknown) => boolean,
  options: { delays?: readonly number[]; sleep?: (ms: number) => Promise<void> } = {},
): Promise<T> {
  const delays = options.delays ?? RETRY_DELAYS_MS;
  const wait = options.sleep ?? sleep;
  for (let attempt = 0; ; attempt++) {
    try {
      return await call();
    } catch (error) {
      if (attempt >= delays.length || !transient(error)) throw error;
      await wait(delays[attempt]);
    }
  }
}

/** The runtime's JSON-RPC code for `unavailable` (docs/api.md, "Errors"). */
const UNAVAILABLE_RPC = -32006;

/** Whether a JSON-RPC error over `/acp` is the runtime's `unavailable`: for now, as while a session changes replica. */
export function unavailableRpc(error: unknown): boolean {
  if (typeof error !== 'object' || error === null) return false;
  const { code, data } = error as { code?: unknown; data?: { code?: unknown } };
  return code === UNAVAILABLE_RPC || data?.code === 'unavailable';
}
