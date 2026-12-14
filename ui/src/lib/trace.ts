/**
 * W3C trace context for the runtime's traces: each user action (sending a message, approving, answering) starts a
 * trace of its own, and the API calls made for it share it, so one click's requests are found together. The browser
 * exports no spans of its own; the ids only join the runtime's spans up.
 */

/** How long after an action the calls made are taken as its. */
const ACTION_MS = 10_000;

let action: { trace: string; until: number } | null = null;

function hex(bytes: number): string {
  const values = crypto.getRandomValues(new Uint8Array(bytes));
  return Array.from(values, (b) => b.toString(16).padStart(2, '0')).join('');
}

function traceparent(trace: string): string {
  return `00-${trace}-${hex(8)}-01`;
}

/** Starts a trace for a user action; returns the `traceparent` for its first message. */
export function startAction(): string {
  action = { trace: hex(16), until: Date.now() + ACTION_MS };
  return traceparent(action.trace);
}

/** The `traceparent` for an API call: in the current action's trace while it's recent, otherwise a trace of its own. */
export function callTraceparent(): string {
  const current = action && Date.now() < action.until ? action.trace : hex(16);
  return traceparent(current);
}
