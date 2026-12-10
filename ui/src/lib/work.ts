import type { WorkCost, WorkCosts, WorkEvent, WorkItem, WorkLink, WorkState } from '#lib/api.ts';
import { clockTime } from '#lib/format.ts';

/** Done or dropped: nothing more happens to it. */
export const settled = (item: Pick<WorkItem, 'state'>) => item.state === 'done' || item.state === 'dropped';

export const stateColor: Record<WorkState, 'primary' | 'secondary' | 'success' | 'info'> = {
  open: 'info',
  active: 'primary',
  done: 'success',
  dropped: 'secondary',
};

export const linkKinds = [
  { value: 'issue', label: 'Issue' },
  { value: 'pull_request', label: 'Pull request' },
  { value: 'session', label: 'Session' },
  { value: 'proposal', label: 'Proposal' },
] as const;

/** Where a link's target lives: on GitHub for issues and pull requests, its page for a session; none for a proposal. */
export function linkHref(link: Pick<WorkLink, 'kind' | 'target'>): string | null {
  const github = /^([^/#]+\/[^/#]+)#(\d+)$/.exec(link.target);
  if (github && link.kind === 'issue') return `https://github.com/${github[1]}/issues/${github[2]}`;
  if (github && link.kind === 'pull_request') return `https://github.com/${github[1]}/pull/${github[2]}`;
  if (link.kind === 'session') return `/sessions/${encodeURIComponent(link.target)}`;
  return null;
}

/** A link in a row's few characters: `#12` for an issue or pull request, as `linkLabel` for the rest. */
export function linkShort(link: Pick<WorkLink, 'kind' | 'target'>): string {
  const github = /#(\d+)$/.exec(link.target);
  if (github && (link.kind === 'issue' || link.kind === 'pull_request')) return `#${github[1]}`;
  return linkLabel(link);
}

export function linkLabel(link: Pick<WorkLink, 'kind' | 'target'>): string {
  const kind = linkKinds.find((k) => k.value === link.kind)?.label ?? link.kind;
  const short = link.kind === 'session' || link.kind === 'proposal' ? link.target.slice(0, 8) : link.target;
  return `${kind} ${short}`;
}

/** The items of a graph as a tree: each item's parts follow it, by rank, with their depth. */
export function tree(items: WorkItem[]): { item: WorkItem; depth: number }[] {
  const byParent = new Map<string | null, WorkItem[]>();
  for (const item of items) {
    const parent = item.parent_id && items.some((i) => i.id === item.parent_id) ? item.parent_id : null;
    byParent.set(parent, [...(byParent.get(parent) ?? []), item]);
  }
  const out: { item: WorkItem; depth: number }[] = [];
  const walk = (parent: string | null, depth: number) => {
    for (const item of (byParent.get(parent) ?? []).sort((a, b) => a.rank - b.rank)) {
      out.push({ item, depth });
      walk(item.id, depth + 1);
    }
  };
  walk(null, 0);
  return out;
}

/** What it's part of, outermost first. */
export function ancestors(item: WorkItem, items: WorkItem[]): WorkItem[] {
  const byId = new Map(items.map((i) => [i.id, i]));
  const chain: WorkItem[] = [];
  for (let at = item.parent_id ? byId.get(item.parent_id) : undefined; at && !chain.includes(at); at = at.parent_id ? byId.get(at.parent_id) : undefined) {
    chain.unshift(at);
  }
  return chain;
}

/** How many of an item's parts, at any depth, are done or dropped, of how many. */
export function progress(item: WorkItem, items: WorkItem[]): { settled: number; total: number } {
  const count = { settled: 0, total: 0 };
  for (const part of items.filter((i) => i.parent_id === item.id)) {
    const below = progress(part, items);
    count.total += 1 + below.total;
    count.settled += (settled(part) ? 1 : 0) + below.settled;
  }
  return count;
}

/**
 * The rows of a graph's tree as shown: done and dropped items only with `finished`, nothing under a collapsed item,
 * and with a `filter`, only the items whose title has it and what they're part of, whatever is collapsed.
 */
export function visibleTree(
  items: WorkItem[],
  { finished, collapsed, filter }: { finished: boolean; collapsed: Set<string>; filter: string },
): { item: WorkItem; depth: number; parts: number }[] {
  const needle = filter.trim().toLowerCase();
  const matched = new Set<string>();
  if (needle) {
    for (const item of items) {
      if (!item.title.toLowerCase().includes(needle) || (!finished && settled(item))) continue;
      matched.add(item.id);
      for (const above of ancestors(item, items)) matched.add(above.id);
    }
  }
  const rows: { item: WorkItem; depth: number; parts: number }[] = [];
  /** The depth of the item whose parts are left out, while walking them. */
  let skipBelow: number | null = null;
  for (const { item, depth } of tree(items)) {
    if (skipBelow !== null && depth > skipBelow) continue;
    skipBelow = null;
    if (needle ? !matched.has(item.id) : !finished && settled(item)) {
      skipBelow = depth;
      continue;
    }
    rows.push({ item, depth, parts: items.filter((i) => i.parent_id === item.id).length });
    if (!needle && collapsed.has(item.id)) skipBelow = depth;
  }
  return rows;
}

/** The siblings of an item, by rank: the items with the same parent. */
export function siblings(items: WorkItem[], item: WorkItem): WorkItem[] {
  return items.filter((i) => i.parent_id === item.parent_id).sort((a, b) => a.rank - b.rank);
}

/** A delay in the largest unit it's a whole number of: "7 days", "12 hours", "30 minutes". */
export function delayLabel(seconds: number): string {
  const units: [string, number][] = [
    ['day', 86_400],
    ['hour', 3_600],
    ['minute', 60],
  ];
  for (const [unit, size] of units) {
    if (seconds % size === 0) return `${seconds / size} ${unit}${seconds === size ? '' : 's'}`;
  }
  return `${seconds} seconds`;
}

/** What a change in an item's history did, in a line. */
export function describeEvent(event: WorkEvent, titleOf: (id: unknown) => string): string {
  const before = event.before ?? {};
  const after = event.after ?? {};
  switch (event.kind) {
    case 'create':
      return `created it`;
    case 'edit':
      return before.title !== after.title ? `renamed it from “${before.title}” to “${after.title}”` : 'edited its description';
    case 'state':
      if (after.never_linked) return `${before.state} → ${after.state}, with its parts, though nothing was ever linked to it: if it had work of its own, add that as a part`;
      return `${before.state} → ${after.state}`;
    case 'move':
      return before.parent_id !== after.parent_id
        ? `moved it under ${after.parent_id ? titleOf(after.parent_id) : 'the top level'}`
        : 'reranked it';
    case 'block': {
      const delay = typeof after.delay === 'number' ? delayLabel(after.delay) : null;
      const edge = `${titleOf(after.blocker)} blocks ${titleOf(after.blocked)}`;
      // With a `before`, the edge was there and only its delay changed.
      if (event.before) return delay ? `${edge} until ${delay} after it's done` : `${edge} only until it's done`;
      return delay ? `${edge}, and for ${delay} after it's done` : edge;
    }
    case 'until':
      return typeof after.blocked_until === 'string' ? `blocked it until ${clockTime(after.blocked_until)}` : 'cleared the date it waited for';
    case 'unblock':
      return `${titleOf(before.blocker)} no longer blocks ${titleOf(before.blocked)}`;
    case 'link':
      return `linked ${linkLabel(after as Pick<WorkLink, 'kind' | 'target'>)}`;
    case 'unlink':
      return `unlinked ${linkLabel(before as Pick<WorkLink, 'kind' | 'target'>)}`;
    case 'link_status':
      return `a link went ${before.status} → ${after.status}`;
    case 'unattended':
      return after.unattended ? 'marked it ready to run unattended' : 'cleared its unattended mark';
    case 'wrap_up':
      return after.wrapped_up ? 'wrapped it up, handing it back unfinished' : 'cleared its wrap-up';
    case 'rename':
      return `renamed the graph to ${after.name}`;
    default:
      return event.kind;
  }
}

/**
 * What an item waits on now: the unfinished items that block it or an item it's part of (blockers are inherited), as
 * the runtime's frontier counts them. Each says which item it blocks when that's an ancestor.
 */
export function waitingOn(item: WorkItem, items: WorkItem[]): { blocker: WorkItem; through: WorkItem | null }[] {
  const byId = new Map(items.map((i) => [i.id, i]));
  const waiting: { blocker: WorkItem; through: WorkItem | null }[] = [];
  const seen = new Set<string>();
  for (let at: WorkItem | undefined = item; at && !seen.has(at.id); at = at.parent_id ? byId.get(at.parent_id) : undefined) {
    seen.add(at.id);
    for (const id of at.blocked_by) {
      const blocker = byId.get(id);
      if (blocker && blocker.state !== 'done' && blocker.state !== 'dropped') {
        waiting.push({ blocker, through: at.id === item.id ? null : at });
      }
    }
  }
  return waiting;
}

/** The repositories of the issues and pull requests an item links, lowercase, in link order. */
export function linkedRepositories(item: Pick<WorkItem, 'links'>): string[] {
  const repos = item.links
    .filter((link) => link.kind === 'issue' || link.kind === 'pull_request')
    .map((link) => link.target.split('#')[0].toLowerCase());
  return [...new Set(repos)];
}

/**
 * The repositories an item names: those of the issues and pull requests it links and where its wrap-up left its work,
 * or, for one that names none, the nearest item it's part of that does.
 */
export function itemRepositories(item: WorkItem, items: WorkItem[]): string[] {
  for (const at of [item, ...ancestors(item, items).reverse()]) {
    const named = [...linkedRepositories(at), ...(at.wrapped_up?.repo ? [at.wrapped_up.repo.toLowerCase()] : [])];
    if (named.length > 0) return [...new Set(named)];
  }
  return [];
}

/**
 * A cost (ADR 37) as a share of the account's five-hour window when the graph's costs say what a dollar takes of it,
 * or else in dollars.
 */
export function costLabel(usd: number, costs: Pick<WorkCosts, 'window_per_dollar'>): string {
  if (costs.window_per_dollar) {
    const share = usd * costs.window_per_dollar * 100;
    return `${share < 10 ? share.toFixed(1).replace(/\.0$/, '') : Math.round(share)}%`;
  }
  return `$${usd < 10 ? usd.toFixed(2) : Math.round(usd)}`;
}

/** What an item's cost says in a few characters: what it cost once done, or ≈ its estimate. */
export function costShort(cost: WorkCost, costs: WorkCosts): string | null {
  if (cost.actual !== null) return costLabel(cost.actual, costs);
  if (cost.estimate) return `≈ ${costLabel(cost.estimate.usd, costs)}`;
  return null;
}

/** What an item's cost says in full: what it cost and the estimate it started with, or its estimate and where that comes from. */
export function costSentence(cost: WorkCost, costs: WorkCosts, items: Pick<WorkItem, 'id' | 'title'>[]): string | null {
  const unit = costs.window_per_dollar ? ' of a window' : '';
  if (cost.actual !== null) {
    const started = cost.started === null ? '' : `; estimated at ≈ ${costLabel(cost.started, costs)} when its work started`;
    return `Cost ${costLabel(cost.actual, costs)}${unit}${started}`;
  }
  const estimate = cost.estimate;
  if (!estimate) return null;
  const range = estimate.low < estimate.high ? ` (${costLabel(estimate.low, costs)}–${costLabel(estimate.high, costs)})` : '';
  const under = estimate.ancestor ? items.find((i) => i.id === estimate.ancestor)?.title : null;
  const from = under ? `${estimate.neighbours} items under ${under}` : `all ${estimate.neighbours} costed items`;
  const model = estimate.model ? " and a model's reading" : "; no model's estimate yet";
  return `≈ ${costLabel(estimate.usd, costs)}${unit}${range}, from ${from}${model}`;
}
