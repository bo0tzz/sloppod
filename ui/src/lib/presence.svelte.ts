import { api } from './api.ts';

/** How often the runtime hears the user is here while a page is visible. */
const EVERY_MS = 5 * 60_000;

/**
 * The user's visits (#137): the runtime is told they're here as the app loads, every few minutes while a page is
 * visible and when it's shown again, and says when their visit before this one ended, which the dashboard's "since you
 * were last here" counts from. A new visit starts after a while away, so `lastVisit` can move on while a tab is open.
 */
class Presence {
  lastVisit = $state<string | null>(null);
  /** Whether the runtime has answered once, so the dashboard knows what it counts from. */
  known = $state(false);

  async #seen() {
    try {
      const { last_visit } = await api.seen();
      this.lastVisit = last_visit;
    } catch {
      // The next one tries again; the dashboard counts from what the runtime kept meanwhile.
    } finally {
      this.known = true;
    }
  }

  /** Follows the user's visits from now on; the return value stops it. */
  start(): () => void {
    void this.#seen();
    const timer = setInterval(() => {
      if (document.visibilityState === 'visible') void this.#seen();
    }, EVERY_MS);
    const onVisible = () => {
      if (document.visibilityState === 'visible') void this.#seen();
    };
    document.addEventListener('visibilitychange', onVisible);
    return () => {
      clearInterval(timer);
      document.removeEventListener('visibilitychange', onVisible);
    };
  }
}

export const presence = new Presence();
