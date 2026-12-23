import { api, type OpenHandler } from './api.ts';

/** The owner's "Open in …" handlers, the runtime's and their own, loaded once for every card that offers them. */
class Handlers {
  list = $state<OpenHandler[]>([]);
  #loading: Promise<void> | null = null;

  /** Loads them, once unless `again`: a card's buttons wait for this, and Settings loads them again after a change. */
  load(again = false): Promise<void> {
    if (!this.#loading || again) {
      this.#loading = api.listHandlers().then(
        (list) => {
          this.list = list;
        },
        () => {
          // Tried again by the next card that asks.
          this.#loading = null;
        },
      );
    }
    return this.#loading;
  }
}

export const openHandlers = new Handlers();
