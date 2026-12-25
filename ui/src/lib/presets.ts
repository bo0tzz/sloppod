/** Session presets: saved ways to start a session, which fill the new-session page. Nothing here imports the app, so
 * it's tested in Node. */

/** A grant of a starting set, as far as a preset holds one. */
type Grant = {
  capability: string;
  params?: { repo?: string; branches?: 'named'; graph?: string; level?: 'read' | 'track' | 'plan'; offered?: string };
  credential?: string;
};

export type GraphLevel = 'read' | 'track' | 'plan';

/** What the new-session page shows of a preset's grants. */
export type PageGrants = {
  repos: { repo: string; credential: string | null; named: boolean }[];
  /** The built-ins among those offered. */
  builtIns: string[];
  /** The user's own capabilities and offered servers, by the name they're granted as. */
  own: string[];
  graphs: { id: string; level: GraphLevel }[];
};

/** A preset's grants, sorted the way the page shows them: repositories, the built-ins it offers, work graphs, and the
 * rest as the user's own capabilities. */
export function pageGrants(grants: readonly Grant[], offered: readonly string[]): PageGrants {
  const page: PageGrants = { repos: [], builtIns: [], own: [], graphs: [] };
  for (const grant of grants) {
    if (grant.capability === 'repo' && grant.params?.repo) {
      page.repos.push({ repo: grant.params.repo, credential: grant.credential ?? null, named: grant.params.branches === 'named' });
    } else if (grant.capability === 'work' && grant.params?.graph) {
      page.graphs.push({ id: grant.params.graph, level: grant.params.level ?? 'track' });
    } else if (offered.includes(grant.capability)) {
      page.builtIns.push(grant.capability);
    } else if (grant.capability !== 'repo' && grant.capability !== 'work') {
      page.own.push(grant.capability);
    }
  }
  return page;
}

/** A preset's first message, with the text given with it where `{text}` stands, or nothing there. */
export const fillTemplate = (template: string, text = '') => template.replaceAll('{text}', () => text).trim();

/** Tags as typed: separated by commas, each trimmed, once whatever the case. */
export function parseTags(typed: string): string[] {
  const tags: string[] = [];
  for (const tag of typed.split(',').map((t) => t.trim())) {
    if (tag && !tags.some((t) => t.toLowerCase() === tag.toLowerCase())) tags.push(tag);
  }
  return tags;
}

/** The first message picking a preset writes: its template with the draft already written where `{text}` stands, or
 * after it when it has no `{text}`, so picking one never throws away what the user wrote. */
export function firstMessage(template: string, draft: string): string {
  const text = draft.trim();
  if (template.includes('{text}') || !text) return fillTemplate(template, text);
  return [template.trim(), text].filter(Boolean).join('\n\n');
}
