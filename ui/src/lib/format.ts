import { zonedDate, type Zone } from './timezone.ts';

const units: [Intl.RelativeTimeFormatUnit, number][] = [
  ['year', 365 * 24 * 3600],
  ['month', 30 * 24 * 3600],
  ['week', 7 * 24 * 3600],
  ['day', 24 * 3600],
  ['hour', 3600],
  ['minute', 60],
];

const relative = new Intl.RelativeTimeFormat(undefined, { numeric: 'auto' });

export function timeAgo(iso: string, now = Date.now()): string {
  const seconds = (Date.parse(iso) - now) / 1000;
  for (const [unit, size] of units) {
    if (Math.abs(seconds) >= size) {
      // Days are counted on the calendar: 34 hours from Sunday evening is Tuesday morning, not "tomorrow".
      if (unit === 'day') return relative.format(calendarDays(new Date(now), new Date(iso)), unit);
      return relative.format(Math.round(seconds / size), unit);
    }
  }
  return 'just now';
}

/** How many midnights lie between `from` and `to`, in local time: negative when `to` is earlier. */
function calendarDays(from: Date, to: Date): number {
  const day = (date: Date) => Date.UTC(date.getFullYear(), date.getMonth(), date.getDate());
  return Math.round((day(to) - day(from)) / 86_400_000);
}

export function absoluteTime(iso: string): string {
  return new Date(iso).toLocaleString();
}

/** A time of day, with the date too when it isn't today. */
export function clockTime(iso: string, now = Date.now()): string {
  const date = new Date(iso);
  const time = date.toLocaleTimeString(undefined, { hour: '2-digit', minute: '2-digit' });
  return date.toDateString() === new Date(now).toDateString()
    ? time
    : `${date.toLocaleDateString(undefined, { weekday: 'short', day: 'numeric', month: 'short' })} ${time}`;
}

/**
 * A time as it reads in `timeZone` (the user's setting; the browser's without one), with the day it is on when that
 * isn't today: "14:05", "Thu 14:05" within a week either side, "3 Nov 14:05" from a week on. `title` has the full date
 * and time. A message's hover and a snooze deadline's "until …" both read this way.
 */
export function timeWithDay(iso: string, timeZone?: Zone, now = Date.now()): { label: string; title: string } {
  const zone = timeZone || undefined;
  const at = new Date(iso);
  const part = (options: Intl.DateTimeFormatOptions, date = at) =>
    new Intl.DateTimeFormat('en-GB', { ...options, timeZone: zone }).format(date);
  const time = part({ hour: '2-digit', minute: '2-digit', hourCycle: 'h23' });
  const day = (date: Date) => {
    const { year, month, day } = zonedDate(zone, date);
    return Date.UTC(year, month - 1, day);
  };
  // Either side of today: a snooze deadline is ahead, a message behind.
  const days = Math.abs(day(new Date(now)) - day(at)) / 86_400_000;
  const label =
    days < 1 ? time : days < 7 ? `${part({ weekday: 'short' })} ${time}` : `${part({ day: 'numeric', month: 'short' })} ${time}`;
  return { label, title: part({ dateStyle: 'full', timeStyle: 'long' }) };
}

/** How long until `iso`, to the minute: "in 1 h 23 min", or "any moment now" once it's less than a minute. */
export function countdown(iso: string, now = Date.now()): string {
  const minutes = Math.ceil((Date.parse(iso) - now) / 60_000);
  if (minutes < 1) return 'any moment now';
  const hours = Math.floor(minutes / 60);
  const rest = minutes % 60;
  return `in ${hours > 0 ? `${hours} h ` : ''}${hours > 0 && rest === 0 ? '' : `${rest} min`}`.trimEnd();
}

/** A length of time, to the minute: "1 h 23 min", "2 h", "12 min". */
export function hoursMinutes(seconds: number): string {
  const minutes = Math.max(0, Math.floor(seconds / 60));
  const hours = Math.floor(minutes / 60);
  const rest = minutes % 60;
  if (hours === 0) return `${rest} min`;
  return rest === 0 ? `${hours} h` : `${hours} h ${rest} min`;
}

/** A size in bytes, in the largest unit that keeps it at one or more, e.g. "1.4 GB" (decimal units, as `df -H`). */
export function bytes(n: number): string {
  const sizes = ['B', 'kB', 'MB', 'GB', 'TB'];
  let unit = 0;
  let value = n;
  while (value >= 1000 && unit < sizes.length - 1) {
    value /= 1000;
    unit++;
  }
  return `${unit === 0 || value >= 100 ? Math.round(value) : value.toFixed(1)} ${sizes[unit]}`;
}

/** A count of tokens, short: `850`, `41k`, `412k`, `1M`, `1.2M`. */
export function tokens(n: number): string {
  if (n < 1000) return String(Math.round(n));
  if (n < 1_000_000) return `${Math.round(n / 1000)}k`;
  const millions = n / 1_000_000;
  return `${Number.isInteger(millions) ? millions : millions.toFixed(1)}M`;
}

/**
 * Past this many tokens of context, a session is costly to carry on in (every call re-reads it all), and the UI says
 * so: in the session list, and as a hint to start a fresh session (#508, docs/practice.md's "Short sessions").
 */
export const CONTEXT_FULL = 200_000;

/** Markdown as one line of plain text, for a preview: no emphasis, code ticks, headings, quotes or list markers, links as their text. */
export function plainLine(markdown: string): string {
  return markdown
    .replace(/!?\[([^\]]*)\]\([^)]*\)/g, '$1')
    .replace(/^\s{0,3}(#{1,6}\s+|>\s?|[-*+]\s+|\d+[.)]\s+)/gm, '')
    .replace(/(\*\*|__|`+|~~)/g, '')
    .replace(/(^|\W)[*_](\S[^*_]*?)[*_](?=\W|$)/g, '$1$2')
    .replace(/\s+/g, ' ')
    .trim();
}

/** A length of time, to the second: "45 s", "3 min 5 s", "1 h 2 min". */
export function minutesSeconds(seconds: number): string {
  const whole = Math.max(0, Math.floor(seconds));
  if (whole >= 3600) return hoursMinutes(whole);
  const minutes = Math.floor(whole / 60);
  return minutes === 0 ? `${whole} s` : `${minutes} min ${whole % 60} s`;
}
