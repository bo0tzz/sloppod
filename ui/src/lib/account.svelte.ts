import { api } from './api.ts';

/**
 * Who the runtime says we are (from the authenticating proxy), and which runtime that is. Read again whenever the
 * runtime may have been redeployed since: on a reconnect, and when the page becomes visible again.
 */
class Account {
  user = $state<string | null>(null);
  /** The runtime's version, e.g. `0.1.2-main.153`. */
  version = $state<string | null>(null);
  /** The commit or release tag the runtime was built from. */
  build = $state<string | null>(null);
  /** Whether the deployment has a preview domain (ADR 34): ports and the pane for shown files need one. */
  previews = $state(false);
  #loaded = false;
  #watching = false;
  #inFlight = false;
  #again = false;

  /**
   * Whether the runtime has been redeployed since this page was built (#448): the JavaScript running here is older
   * than what the runtime would serve now, and a reload picks the new bundle up. Neither side naming a build, or the
   * two naming the same one, is not a mismatch.
   */
  get outdated(): boolean {
    return pageBuild !== '' && this.build !== null && this.build !== pageBuild;
  }

  /** Reads it unless it has been read already, and rereads it whenever the page becomes visible again. */
  load() {
    if (!this.#watching) {
      this.#watching = true;
      document.addEventListener('visibilitychange', () => {
        if (document.visibilityState === 'visible') this.refresh();
      });
    }
    if (!this.#loaded) this.refresh();
  }

  refresh() {
    // Asked for while a read is under way, it reads again after that one: it may have been answered before a redeploy.
    if (this.#inFlight) {
      this.#again = true;
      return;
    }
    this.#inFlight = true;
    api
      .me()
      .then(({ user, version, build, previews }) => {
        this.user = user;
        this.version = version;
        this.build = build;
        this.previews = previews ?? false;
        this.#loaded = true;
      })
      .catch(() => {})
      .finally(() => {
        this.#inFlight = false;
        if (this.#again) {
          this.#again = false;
          this.refresh();
        }
      });
  }
}

export const account = new Account();

/** The commit or tag this page's bundle was built from: the `SLOPPOD_BUILD` the Containerfile built it with, the same
 * value the runtime takes its own `build` from. Empty for a build that didn't name one. */
export const pageBuild: string = __SLOPPOD_BUILD__;

const SOURCE = 'https://github.com/bo0tzz/sloppod';

/** Where to read about a build: its commit, its release for a `v…` tag, or else the repository. */
export function sourceLink(build: string | null): string {
  if (build && /^[0-9a-f]{40}$/.test(build)) return `${SOURCE}/commit/${build}`;
  if (build && /^v\d/.test(build)) return `${SOURCE}/releases/tag/${build}`;
  return SOURCE;
}
