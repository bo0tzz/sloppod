// What a usage window is called and how long it lasts, from the name the runtime reports it by: Claude's
// (`five_hour`, `seven_day` and the weekly windows of one model, `overage`) and `<n>_<unit>` for ChatGPT's.

/** Claude's weekly windows that count one model's use alone: when one runs out, other models keep working. */
const modelWindows: Record<string, string> = {
  seven_day_opus: 'Opus',
  seven_day_sonnet: 'Sonnet',
  seven_day_overage_included: 'Fable',
};

const named: Record<string, string> = {
  five_hour: '5-hour',
  '1_day': 'Day',
  seven_day: 'Week',
  overage: 'Usage credits',
};

const units: Record<string, number> = { minute: 60, hour: 3600, day: 86400 };

/** The model a window counts alone, as Claude names it, if it's one of those. */
export function windowModel(window: string): string | undefined {
  return modelWindows[window];
}

export function windowLabel(window: string): string {
  if (window in named) return named[window];
  const model = windowModel(window);
  if (model) return `${model} week`;
  const weekly = /^seven_day_(.+)$/.exec(window);
  if (weekly) return `${weekly[1].replaceAll('_', ' ')} week`;
  const [, n, unit] = /^(\d+)_(minute|hour|day)$/.exec(window) ?? [];
  if (n) return `${n} ${unit}${n === '1' ? '' : 's'}`;
  return window.replaceAll('_', ' ');
}

/** What a window limits, for the meter's tooltip. */
export function windowHelp(window: string): string | undefined {
  const model = windowModel(window);
  if (model) return `Counts ${model} use alone: once it runs out, ${model} needs usage credits and other models keep working`;
  if (window === 'overage') return 'Usage credits spent of their monthly limit, once the included usage runs out';
  if (window.startsWith('seven_day_')) return 'A weekly limit of part of the account’s use';
  return undefined;
}

/** A window's length in seconds, for putting the shortest first: an account-wide window before the narrower ones of
 * the same length, then names it doesn't know, and usage credits last. */
export function windowLength(window: string): number {
  if (window === 'overage') return Infinity;
  if (window === 'five_hour') return 5 * 3600;
  if (window === 'seven_day') return 7 * 86400;
  if (window.startsWith('seven_day_')) return 7 * 86400 + 1;
  const [, n, unit] = /^(\d+)_(minute|hour|day)$/.exec(window) ?? [];
  return n ? Number(n) * units[unit] : Number.MAX_VALUE;
}
