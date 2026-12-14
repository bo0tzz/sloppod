/**
 * What the browser keeps per session across a page reload: the message box's text (the new session page's as
 * session `new`), and messages sent but not yet
 * confirmed by the runtime, so a reload in between doesn't lose them. Both live in `localStorage`, which only ever
 * helps: when it's full, denied or missing, everything works as before, without surviving a reload.
 */

import type { Upload } from './api.ts';
import type { Attachment } from './images.ts';
import { readStored as read, writeStored as write } from './storage.ts';

/** A message the user sent: its id, its text, any images, and any files uploaded for it to link to. */
export type Outgoing = { id: string; text: string; images?: Attachment[]; files?: Upload[] };

const draftKey = (session: string) => `sloppod.draft.${session}`;
const unconfirmedKey = (session: string) => `sloppod.unconfirmed.${session}`;

export function loadDraft(session: string): string {
  return read(draftKey(session)) ?? '';
}

export function saveDraft(session: string, text: string) {
  write(draftKey(session), text.trim() ? text : null);
}

const answerKey = (session: string, question: string) => `sloppod.answer.${session}.${question}`;

/** The answer being written to a question, by its key (`questionKey`): its fields' values and the step it's on. */
export type AnswerDraft = { values: Record<string, unknown>; step: number };

export function loadAnswer(session: string, question: string): AnswerDraft | null {
  try {
    const stored = JSON.parse(read(answerKey(session, question)) ?? 'null');
    return stored && typeof stored.values === 'object' && typeof stored.step === 'number' ? stored : null;
  } catch {
    return null;
  }
}

/** Keeps the answer being written, or forgets it (`null`) once the question is answered or dismissed. */
export function saveAnswer(session: string, question: string, draft: AnswerDraft | null) {
  write(answerKey(session, question), draft ? JSON.stringify(draft) : null);
}

export function loadUnconfirmed(session: string): Outgoing[] {
  try {
    const stored = JSON.parse(read(unconfirmedKey(session)) ?? '[]');
    return Array.isArray(stored) ? stored.filter((m) => typeof m?.id === 'string' && typeof m?.text === 'string') : [];
  } catch {
    return [];
  }
}

export function saveUnconfirmed(session: string, messages: Outgoing[]) {
  const key = unconfirmedKey(session);
  if (!messages.length) {
    write(key, null);
    return;
  }
  // Images can be more than the browser keeps; their text is still worth keeping.
  if (!write(key, JSON.stringify(messages))) write(key, JSON.stringify(messages.map(({ images: _, ...text }) => text)));
}
