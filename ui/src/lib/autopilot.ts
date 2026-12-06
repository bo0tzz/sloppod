import type { AutopilotPace, AutopilotRun } from '#lib/api.ts';

/** How a run going paces itself, in a line. */
export function paceLine(pace: AutopilotPace): string {
  const percent = (n: number) => `${(n * 100).toFixed(1)}%`;
  const others = pace.others ?? null;
  const rate =
    pace.rate === null
      ? 'no rate measured yet'
      : others === null
        ? `${percent(pace.rate)} of the window an hour per session, by the account's whole use`
        : `${percent(pace.rate)} of the window an hour per session by what they spend, ${percent(others)} an hour for the account's other use`;
  const room = pace.target === null ? '' : `, room for ${pace.target} session${pace.target === 1 ? '' : 's'}`;
  const last = pace.last_window ? ', in its last window' : '';
  const waiting = pace.waiting ? `. Starting nothing now: ${pace.waiting}.` : '.';
  return `Pacing: ${rate}${room}${last}${waiting}`;
}

/** Whether it starts nothing more and has told its sessions to wrap up: 20 minutes before its end, or stopped so. */
export const draining = (run: AutopilotRun) => !!run.stop_requested_at || new Date(run.ends_at).getTime() - Date.now() <= 20 * 60_000;
