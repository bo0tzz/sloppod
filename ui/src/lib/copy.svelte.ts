import { readStored, writeStored } from './storage.ts';

/**
 * Writes `text` to the clipboard, and says whether the browser took it. A browser writes only within the user's click,
 * and Safari counts that strictly: text that's still on its way (a link the runtime is making) goes as a `ClipboardItem`
 * holding the promise, started here in the click, where the browser has it; otherwise, or if that's refused, it's
 * written as text once it's there. A `text` promise that rejects rejects this too, with nothing written.
 */
export async function writeClipboard(text: string | Promise<string>): Promise<boolean> {
  const pending = Promise.resolve(text);
  let item: Promise<void> | null = null;
  try {
    if (typeof ClipboardItem !== 'undefined' && typeof navigator.clipboard?.write === 'function') {
      const blob = pending.then((value) => new Blob([value], { type: 'text/plain' }));
      // A browser that refuses the item without reading it leaves this unread.
      blob.catch(() => undefined);
      item = navigator.clipboard.write([new ClipboardItem({ 'text/plain': blob })]);
      // Awaited below once the text is there; until then a refusal isn't unhandled.
      item.catch(() => undefined);
    }
  } catch {
    item = null;
  }
  const value = await pending;
  if (item) {
    try {
      await item;
      return true;
    } catch {
      // Not supported with a promise, or refused: try plain text.
    }
  }
  try {
    await navigator.clipboard.writeText(value);
    return true;
  } catch {
    // The clipboard needs a secure context and the user's permission.
    return false;
  }
}

export type CopyState = 'idle' | 'copied' | 'failed';

/**
 * A Copy button's state: copied, or refused by the browser, which stays until the next try. `key` tells apart the
 * things one list copies; `resetMs` returns a copied state to idle after that long.
 */
export class Copier {
  state = $state<CopyState>('idle');
  key = $state<string | null>(null);
  #resetMs: number | null;
  #timer: ReturnType<typeof setTimeout> | undefined;

  constructor(resetMs: number | null = 2000) {
    this.#resetMs = resetMs;
  }

  /** What copying `key` came to. */
  of(key: string | null = null): CopyState {
    return this.key === key ? this.state : 'idle';
  }

  /** Copies `text`; rejects, leaving the state idle, if `text` does. */
  async copy(text: string | Promise<string>, key: string | null = null): Promise<boolean> {
    clearTimeout(this.#timer);
    this.key = key;
    this.state = 'idle';
    const copied = await writeClipboard(text);
    this.key = key;
    this.state = copied ? 'copied' : 'failed';
    if (copied && this.#resetMs !== null) this.#timer = setTimeout(() => (this.state = 'idle'), this.#resetMs);
    return copied;
  }
}

const COPY_ON_PUBLISH = 'sloppod.copy-on-publish';

/** Whether publishing puts the public link on the clipboard: on unless turned off, in this browser. */
class PublishCopy {
  enabled = $state(readStored(COPY_ON_PUBLISH) !== 'off');

  set(enabled: boolean) {
    this.enabled = enabled;
    writeStored(COPY_ON_PUBLISH, enabled ? null : 'off');
  }
}

export const publishCopy = new PublishCopy();

/** A clipboard write started before its text is known: `give` it the text, or `null` for none. */
export type PendingCopy = { give: (text: string | null) => void; outcome: Promise<CopyState> };

/**
 * Starts a clipboard write now, in the user's click, for text that comes later (a link the runtime is making). A
 * browser holds such a write only so long, so it's given up after `deadlineMs`; `outcome` is then idle, as it is for
 * no text, and the caller offers a button instead.
 */
export function startCopy(deadlineMs = 30_000): PendingCopy {
  let give: (text: string | null) => void = () => undefined;
  const text = new Promise<string>((resolve, reject) => {
    give = (value) => (value === null ? reject(new Error('nothing to copy')) : resolve(value));
  });
  const timer = setTimeout(() => give(null), deadlineMs);
  const outcome = writeClipboard(text)
    .then((copied): CopyState => (copied ? 'copied' : 'failed'), (): CopyState => 'idle')
    .finally(() => clearTimeout(timer));
  return { give, outcome };
}
