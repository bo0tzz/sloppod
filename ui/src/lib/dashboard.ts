import type { Proposal } from './api.ts';

/** A pull request's or stack's repository and the branches it proposes, from its base up; none for other kinds. */
function branches(proposal: Proposal): { repo: string; base?: string; heads: string[] } {
  const payload = proposal.payload as { repo?: unknown; base?: unknown; head?: unknown; pull_requests?: unknown };
  const repo = typeof payload.repo === 'string' ? payload.repo.toLowerCase() : '';
  const base = typeof payload.base === 'string' ? payload.base : undefined;
  if (proposal.kind === 'github.pr.create' && typeof payload.head === 'string') return { repo, base, heads: [payload.head] };
  if (proposal.kind === 'github.stack.create' && Array.isArray(payload.pull_requests)) {
    const heads = (payload.pull_requests as { head?: unknown }[]).map((pull) => pull.head).filter((head) => typeof head === 'string');
    return { repo, base, heads };
  }
  return { repo, heads: [] };
}

/**
 * Proposals in the order to review them (#137): oldest first, except that a pull request or stack onto another one's
 * branch comes after it, so each is reviewed on top of what it builds on. (A stack's own pull requests are in it from
 * the base up already.)
 */
export function reviewOrder<T extends Proposal>(proposals: T[]): T[] {
  const sorted = [...proposals].sort((a, b) => a.created_at.localeCompare(b.created_at));
  const proposed = sorted.map((proposal) => ({ proposal, ...branches(proposal) }));
  const ordered: T[] = [];
  const placed = new Set<string>();
  const place = (entry: (typeof proposed)[number]) => {
    if (placed.has(entry.proposal.id)) return;
    placed.add(entry.proposal.id);
    const under = proposed.find(
      (other) => other !== entry && entry.base !== undefined && other.repo === entry.repo && other.heads.includes(entry.base),
    );
    if (under) place(under);
    ordered.push(entry.proposal);
  };
  for (const entry of proposed) place(entry);
  return ordered;
}

/** Whether something happened after the dashboard's anchor, to mark it new. */
export const isNew = (at: string | undefined | null, since: string | undefined): boolean =>
  Boolean(at && since && Date.parse(at) > Date.parse(since));
