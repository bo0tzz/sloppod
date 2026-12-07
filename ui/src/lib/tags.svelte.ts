import type { Session, SessionTag, Tag } from './api.ts';
import { readStored, writeStored } from './storage.ts';

/** What the session list is narrowed to (ADR 31): tags by id, and `UNTAGGED` for the sessions without any. */
export const UNTAGGED = 'untagged';
const KEY = 'sloppod.tag-filter';

/**
 * The tags the session list is narrowed to, shared by the list page and the sidebar and kept across reloads. A session
 * shows when it carries any of them, or has none and `UNTAGGED` is chosen; nothing chosen shows every session.
 */
class TagFilter {
  chosen = $state<string[]>(read());

  has(id: string) {
    return this.chosen.includes(id);
  }

  toggle(id: string) {
    this.chosen = this.has(id) ? this.chosen.filter((chosen) => chosen !== id) : [...this.chosen, id];
    writeStored(KEY, this.chosen.length > 0 ? JSON.stringify(this.chosen) : null);
  }

  clear() {
    this.chosen = [];
    writeStored(KEY, null);
  }

  /** What's chosen that some session carries: a tag deleted or merged away since narrows nothing. */
  active(sessions: Session[]): string[] {
    const carried = new Set(sessions.flatMap((session) => (session.tags.length > 0 ? session.tags.map((tag) => tag.id) : [UNTAGGED])));
    return this.chosen.filter((id) => carried.has(id));
  }

  /** The sessions the filter lets through. */
  apply(sessions: Session[]): Session[] {
    const active = this.active(sessions);
    if (active.length === 0) return sessions;
    return sessions.filter((session) =>
      session.tags.length === 0 ? active.includes(UNTAGGED) : session.tags.some((tag) => active.includes(tag.id)),
    );
  }
}

function read(): string[] {
  try {
    const stored = JSON.parse(readStored(KEY) ?? '[]');
    return Array.isArray(stored) ? stored.filter((id) => typeof id === 'string') : [];
  } catch {
    return [];
  }
}

export const tagFilter = new TagFilter();

/** The tags the sessions carry, the most used first, with how many carry each. */
export function tagsInUse(sessions: Session[]): (SessionTag & { count: number })[] {
  const counts = new Map<string, SessionTag & { count: number }>();
  for (const session of sessions) {
    for (const tag of session.tags) {
      const seen = counts.get(tag.id);
      counts.set(tag.id, { ...tag, count: (seen?.count ?? 0) + 1 });
    }
  }
  return [...counts.values()].sort((a, b) => b.count - a.count || a.name.localeCompare(b.name));
}

/** Whether a tag's rule, `owner/name` with `*` for any run of characters, matches a repository, whatever the case. */
const ruleMatches = (rule: string, repo: string) =>
  new RegExp(`^${rule.split('*').map((part) => part.replace(/[.*+?^${}()|[\]\\]/g, '\\$&')).join('.*')}$`, 'i').test(repo);

/**
 * The tags a new session gets for its repositories by the rules, as the runtime applies them: for each repository, the
 * user's tags whose rule matches it, or, when none does, one named after it (theirs if they have it, else made then).
 */
export function ruleTags(tags: Tag[], repos: string[]): string[] {
  const names: string[] = [];
  for (const repo of repos) {
    const matching = tags.filter((tag) => tag.rules.some((rule) => ruleMatches(rule, repo))).map((tag) => tag.name);
    const named = tags.find((tag) => tag.name.toLowerCase() === repo.toLowerCase())?.name ?? repo;
    for (const name of matching.length > 0 ? matching : [named]) {
      if (!names.some((known) => known.toLowerCase() === name.toLowerCase())) names.push(name);
    }
  }
  return names;
}

/** The most tags a new session starts with, besides those its repositories' rules give it, as the runtime allows. */
export const MAX_STARTING_TAGS = 20;
