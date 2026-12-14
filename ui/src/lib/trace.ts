/**
 * W3C trace context for the runtime's traces: each API call, and each message sent, starts a trace of its own, which
 * the runtime's spans for it join. The browser exports no spans of its own.
 */

function hex(bytes: number): string {
  const values = crypto.getRandomValues(new Uint8Array(bytes));
  return Array.from(values, (b) => b.toString(16).padStart(2, '0')).join('');
}

/** A `traceparent` starting a new trace. */
export function newTraceparent(): string {
  return `00-${hex(16)}-${hex(8)}-01`;
}
