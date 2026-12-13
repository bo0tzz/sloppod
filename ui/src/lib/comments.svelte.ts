import type { LineComment, ReviewFinding } from '#lib/api.ts';
import type { DiffLine } from '#lib/diff.ts';
import { readStored, writeStored } from '#lib/storage.ts';

/** A comment on lines kept as a draft until the user rejects the change with it; `key` tells drafts apart. */
export type DraftComment = LineComment & { key: string };

/** Lines a comment is being written on, and the draft it edits, if it does. */
export type Composing = Omit<LineComment, 'body' | 'suggestion'> & { key?: string; body: string; suggestion?: string };

/** The line a diff row has on `side`, if it has one there: a removed line only on the old side, an added one only on the new. */
export function lineOn(row: DiffLine, side: 'old' | 'new'): number | undefined {
  if (row.type !== 'add' && row.type !== 'del' && row.type !== 'ctx') return undefined;
  return side === 'old' ? row.oldNo : row.newNo;
}

/** The side a comment ending on `row` is on: the old one for a removed line, else the new. */
export const sideOf = (row: DiffLine): 'old' | 'new' => (row.type === 'del' ? 'old' : 'new');

/** Whether a comment or finding on `side`, ending at `end`, goes under `row`. */
export function endsAt(row: DiffLine, side: 'old' | 'new', end: number): boolean {
  return sideOf(row) === side && lineOn(row, side) === end;
}

const storageKey = (proposal: string) => `sloppod.comments.${proposal}`;

/**
 * The line comments on one proposal's diff (#52): the user's drafts, kept in the browser per proposal and version so
 * they survive closing the modal but not a push that moves the lines, and the reviewer's findings on the same lines.
 */
export class LineComments {
  drafts = $state<DraftComment[]>([]);
  composing = $state<Composing | null>(null);
  /** The automated reviewer's open findings on this version, shown at their lines (new side). */
  findings = $state<ReviewFinding[]>([]);
  #next = 0;

  constructor(
    readonly proposal: string,
    readonly version: string,
  ) {
    try {
      const stored = JSON.parse(readStored(storageKey(proposal)) ?? 'null') as { version: string; drafts: LineComment[] } | null;
      if (stored?.version === version) this.drafts = stored.drafts.map((draft) => ({ ...draft, key: this.#key() }));
    } catch {
      // A store that doesn't parse holds no drafts.
    }
  }

  #key() {
    return `d${this.#next++}`;
  }

  #persist() {
    const drafts = this.comments();
    writeStored(storageKey(this.proposal), drafts.length ? JSON.stringify({ version: this.version, drafts }) : null);
  }

  /** Starts writing a comment on lines, or edits a draft. */
  compose(target: Composing) {
    this.composing = target;
  }

  edit(key: string) {
    const draft = this.drafts.find((d) => d.key === key);
    if (draft) this.composing = { ...draft };
  }

  cancel() {
    this.composing = null;
  }

  /** Keeps what's being written as a draft; an empty body keeps nothing. */
  save() {
    const composing = this.composing;
    if (!composing || !composing.body.trim()) return;
    const { key, ...comment } = composing;
    const draft: DraftComment = { ...comment, body: comment.body.trim(), key: key ?? this.#key() };
    if (draft.suggestion === undefined) delete draft.suggestion;
    this.drafts = key ? this.drafts.map((d) => (d.key === key ? draft : d)) : [...this.drafts, draft];
    this.composing = null;
    this.#persist();
  }

  remove(key: string) {
    this.drafts = this.drafts.filter((d) => d.key !== key);
    if (this.composing?.key === key) this.composing = null;
    this.#persist();
  }

  /** Forgets every draft: they were sent, or the proposal was decided. */
  clear() {
    this.drafts = [];
    this.composing = null;
    writeStored(storageKey(this.proposal), null);
  }

  /** The drafts as the runtime takes them. */
  comments(): LineComment[] {
    return this.drafts.map(({ key: _key, ...comment }) => comment);
  }

  /** The drafts under `row` of `path`'s diff (on a stack's `head`). */
  draftsAt(path: string, head: string | undefined, row: DiffLine): DraftComment[] {
    return this.drafts.filter((d) => d.path === path && d.head === head && endsAt(row, d.side, d.end_line ?? d.line));
  }

  findingsAt(path: string, row: DiffLine): ReviewFinding[] {
    return this.findings.filter((f) => f.path === path && f.line !== undefined && endsAt(row, 'new', f.end_line ?? f.line));
  }

  /** Whether the comment being written goes under `row`. */
  composingAt(path: string, head: string | undefined, row: DiffLine): boolean {
    const c = this.composing;
    return !!c && c.path === path && c.head === head && endsAt(row, c.side, c.end_line ?? c.line);
  }
}
