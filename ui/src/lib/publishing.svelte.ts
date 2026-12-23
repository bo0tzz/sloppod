import { SvelteMap, SvelteSet, createSubscriber } from 'svelte/reactivity';
import type { Publication } from './api.ts';
import { timeAgo } from './format.ts';

const tick = createSubscriber((update) => {
  const timer = setInterval(update, 30_000);
  return () => clearInterval(timer);
});

/** The time now, read reactively: what reads it updates every 30 seconds while shown, so a link that expires moves
 * to ended and its "expires in …" counts down. */
export const clock = {
  get now() {
    tick();
    return Date.now();
  },
};

/** How long a public link lasts when it's published (ADR 34), by proposal or from a shown file's card: days, or never. */
export const PUBLISH_FOR = [
  { value: 'never', label: 'until you revoke it' },
  { value: '1', label: 'a day' },
  { value: '7', label: 'a week' },
  { value: '30', label: '30 days' },
] as const;

export type PublishFor = (typeof PUBLISH_FOR)[number]['value'];

export const DEFAULT_PUBLISH_FOR: PublishFor = 'never';

/** How many times a link can be opened before it's revoked, when it's published from a shown file's card. */
export const PUBLISH_VIEWS = [
  { value: 'any', label: 'any number of times' },
  { value: '1', label: 'once' },
  { value: '5', label: '5 times' },
  { value: '25', label: '25 times' },
  { value: '100', label: '100 times' },
] as const;

export type PublishViews = (typeof PUBLISH_VIEWS)[number]['value'];

/** The `views` a choice sends: none for any number. */
export const publishViews = (choice: PublishViews): number | undefined => (choice === 'any' ? undefined : Number(choice));

/** The `expires_at` a choice sends: none for never. */
export function publishExpiry(choice: PublishFor, now = Date.now()): string | undefined {
  return choice === 'never' ? undefined : new Date(now + Number(choice) * 86_400_000).toISOString();
}

/** A publication's expiry from now: "expires in 3 days", "expired 2 hours ago", or none. */
export function expiryText(expiresAt: string | undefined, now = Date.now()): string | null {
  if (!expiresAt) return null;
  return `${Date.parse(expiresAt) > now ? 'expires' : 'expired'} ${timeAgo(expiresAt, now)}`;
}

/** Whether a publication's link still serves: not revoked, nor past its expiry (which the hourly sweep revokes later). */
export const isLive = (publication: { revoked_at?: string; expires_at?: string }, now = Date.now()) =>
  !publication.revoked_at && !(publication.expires_at && Date.parse(publication.expires_at) <= now);

/** Why a publication no longer serves, and since when: the sweep revokes an expired one at its expiry. */
export function endedText(
  publication: { revoked_at?: string; expires_at?: string; views_left?: number },
  now = Date.now(),
): string {
  const expired =
    publication.expires_at &&
    Date.parse(publication.expires_at) <= now &&
    (!publication.revoked_at || Date.parse(publication.revoked_at) >= Date.parse(publication.expires_at));
  if (expired) return expiryText(publication.expires_at, now)!;
  if (!publication.revoked_at) return '';
  // Its last view revoked it.
  if (publication.views_left === 0) return `used up ${timeAgo(publication.revoked_at, now)}`;
  return `revoked ${timeAgo(publication.revoked_at, now)}`;
}

/** How long a publication made in this tab is marked "just published" in its session's side panel. */
export const JUST_PUBLISHED_MS = 5 * 60_000;

/**
 * What this tab published and revoked, by publication id, for the views that show it before their records are fetched
 * again: a shown file's card, and its session's side panel, which marks one published here for a while.
 */
class PublishedHere {
  /** When each was published here, with what publishing returned, if it did (an approved proposal names only its id). */
  published = new SvelteMap<string, { at: number; publication?: Publication }>();
  revoked = new SvelteSet<string>();
  /** Publish proposals approved here: what one publishes is marked once it's carried out, wherever this tab hears of it. */
  approved = new SvelteSet<string>();

  publish(id: string, publication?: Publication, at = Date.now()) {
    this.published.set(id, { at, publication });
  }

  revoke(id: string) {
    this.revoked.add(id);
  }

  /** Whether it was published here within the last few minutes. */
  isJust(id: string, now = Date.now()): boolean {
    const at = this.published.get(id)?.at;
    return at !== undefined && now - at < JUST_PUBLISHED_MS;
  }
}

export const publishedHere = new PublishedHere();
