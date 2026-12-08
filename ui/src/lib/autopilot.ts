import type { AutopilotPace, AutopilotRun, AutopilotRunSession } from '#lib/api.ts';
import { clockTime } from '#lib/format.ts';

/** Whether it starts nothing more and has told its sessions to wrap up: 20 minutes before its end, or stopped so. */
export const draining = (run: AutopilotRun) => !!run.stop_requested_at || new Date(run.ends_at).getTime() - Date.now() <= 20 * 60_000;

/** Whether a session of a run going holds one of its slots: up, and still the run's. */
export const holdsSlot = (s: AutopilotRunSession) => s.current && !s.deleted && s.phase !== 'parked' && s.phase !== 'stopped';

/** What a pace's rate is by, shown by it, with what that means. A runtime from before `rate_by` is told by `others`. */
export function rateBy(pace: AutopilotPace): { label: string; help: string } | null {
  if (pace.rate === null) return null;
  const by = pace.rate_by ?? (pace.others != null ? 'spend' : 'slots');
  const labels: Record<string, { label: string; help: string }> = {
    spend: { label: 'by spend', help: "What the run's sessions spent over the last 30 minutes, in window by the account's fit" },
    blend: { label: 'by spend, early', help: "The run's spend, leaning on its finished sessions' while it has measured less than half a slot-hour" },
    finished: { label: 'finished sessions', help: 'What its finished sessions spent per hour of slot time, as it has too little to measure' },
    last: { label: 'last measured', help: 'Its last rate by spend, as it has too little slot time to measure now' },
    slots: { label: 'whole account', help: "The account's whole rise over the time the run's slots were held, its other use included" },
  };
  return labels[by] ?? { label: by, help: '' };
}

export type RunState = { state: string; label: string; color: 'primary' | 'secondary' | 'success' | 'warning' | 'danger' | 'info' };

/** Where the run going stands, for its badge: the runtime's reason when it waits. */
export function runState(run: AutopilotRun): RunState {
  if (run.ends_stuck_at) return { state: 'stuck', label: `stuck until ${clockTime(run.ends_stuck_at)}`, color: 'danger' };
  if (draining(run)) return { state: 'draining', label: 'draining', color: 'secondary' };
  const waiting = run.pace ? run.pace.waiting : run.waiting_on ? 'nothing it may start is ready' : null;
  if (waiting) return { state: 'waiting', label: `waiting: ${waiting}`, color: 'warning' };
  if (run.pace?.last_window) return { state: 'last_window', label: 'last window', color: 'info' };
  return run.pace ? { state: 'pacing', label: 'pacing', color: 'success' } : { state: 'running', label: 'running', color: 'success' };
}

/** A share of the week, with a decimal below 10% so a small estimate doesn't read as none. */
export const weekShare = (fraction: number) => `${(fraction * 100).toFixed(fraction < 0.1 ? 1 : 0)}%`;
