// Using one of the resets of its limits a ChatGPT login holds: which one, and whether its limits allow one now.
import type { BankedReset, BankedResets, Quota, ResetOutcome } from './api.ts';

/** How close to its expiry a reset may be used whatever its windows' use: ChatGPT's last 48 hours. */
const LAST_HOURS = 48 * 3600_000;

/** The reset the runtime uses: the first to expire, one that doesn't expire last. */
export function resetToUse(banked: BankedResets, now = Date.now()): BankedReset | undefined {
  const at = (reset: BankedReset) => (reset.expires_at ? Date.parse(reset.expires_at) : Infinity);
  return banked.resets.filter((reset) => at(reset) > now).sort((a, b) => at(a) - at(b))[0];
}

/**
 * Whether ChatGPT's limits allow using `reset` now, as the quota was last read: while one of the windows it refills has
 * less than 80% left, or any of it used in the reset's last 48 hours. Unknown use doesn't stop it: ChatGPT decides, and
 * says `nothing_to_reset` without using one.
 */
export function resetAllowed(quota: Quota, reset: BankedReset | undefined, now = Date.now()): boolean {
  const clears = reset?.clears?.length ? reset.clears : undefined;
  const windows = quota.windows.filter((window) => !clears || clears.includes(window.window));
  if (windows.length === 0) return true;
  const expiresAt = reset?.expires_at ? Date.parse(reset.expires_at) : Infinity;
  const least = expiresAt - now <= LAST_HOURS ? 0 : 0.2;
  return windows.some((window) => {
    const used = window.utilization ?? (window.status === 'rejected' ? 1 : null);
    return used === null || used > least;
  });
}

/** What allows a reset, for when the limits as last read don't. */
export const NOT_ALLOWED =
  "ChatGPT allows using a reset only once one of the login's windows has less than 80% left (any use in the reset's last 48 hours).";

/** What the owner is told of each outcome. */
export function outcomeMessage(outcome: ResetOutcome, windows: number): { ok: boolean; text: string } {
  switch (outcome) {
    case 'reset':
      return { ok: true, text: windows > 0 ? `Reset used: ${windows} ${windows === 1 ? 'window' : 'windows'} refilled.` : 'Reset used.' };
    case 'already_redeemed':
      return { ok: true, text: 'Reset used: an earlier try had got through.' };
    case 'nothing_to_reset':
      return { ok: false, text: `No reset was used: ${NOT_ALLOWED}` };
    case 'no_credit':
      return { ok: false, text: 'No reset was used: the login holds no such reset any more.' };
  }
}
