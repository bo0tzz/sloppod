// The runtime's boards (ADR 33, `docs/api.md` "Boards"), in memory. A work session with a repository has a session
// post there while it hasn't ended; its branches and pull requests are what `/_mock/board` says they are, since the
// mock has no GitHub to compare branches against.
import { pullUrl } from '../src/lib/forge.ts';
import { sessionWorkItem, workItem } from './work.mjs';

/** Branch, pull request and plan posts by session id: { repo?, branches: [...], pull_requests: [...], plans: [...] }. */
const posts = new Map();

const ended = (data) => data.deleted_at || data.archived_at || data.settled_at || data.phase === 'stopped';

/** Sets a session's branch, pull request and plan posts, as pushes, the pull request watcher and `post_plan` would. */
export function setBoardPosts(session, { repo, branches = [], pull_requests = [], plans = [] }) {
  const now = new Date().toISOString();
  posts.set(session.data.id, {
    repo: (repo ?? session.data.repo ?? '').toLowerCase(),
    branches: branches.map((b) => ({ base: 'main', files: [], updated_at: now, ...b })),
    pull_requests: pull_requests.map((pr) => ({ base: 'main', state: 'OPEN', created_at: now, updated_at: now, ...pr })),
    plans: plans.map((p, i) => ({ id: `plan-${i}`, paths: [], created_at: now, updated_at: now, ...p })),
  });
}

function board(repo, sessions) {
  const out = [];
  for (const { data } of sessions.values()) {
    if (data.kind !== 'work' || ended(data)) continue;
    const own = data.repo?.toLowerCase() === repo;
    const posted = posts.get(data.id);
    const pushed = posted?.repo === repo ? posted : null;
    if (!own && !pushed) continue;
    const linked = sessionWorkItem(data.id);
    out.push({
      id: data.id,
      title: data.title,
      phase: data.phase,
      parent_id: data.parent_id ?? null,
      item: linked ? { ...linked, graph_id: workItem(linked.id).graph_id } : null,
      started_at: own ? data.created_at : null,
      branches: (pushed?.branches ?? []).filter((b) => b.files.length > 0),
      pull_requests: (pushed?.pull_requests ?? []).map((pr) => ({
        url: pullUrl(repo, pr.number),
        ...pr,
      })),
      plans: pushed?.plans ?? [],
      first: own ? data.created_at : (pushed.branches[0]?.updated_at ?? data.created_at),
    });
  }
  return out.sort((a, b) => Date.parse(a.first) - Date.parse(b.first)).map(({ first: _, ...s }) => s);
}

export function handleBoards(req, res, parts, { json, sessions }) {
  if (req.method !== 'GET') return json(res, 405, { error: 'method not allowed' });
  if (parts.length === 1) {
    const repos = new Set([...sessions.values()].map((s) => s.data.repo?.toLowerCase()).filter(Boolean));
    for (const p of posts.values()) if (p.repo) repos.add(p.repo);
    const listed = [...repos]
      .map((repo) => ({ repo, sessions: board(repo, sessions).length }))
      .filter((b) => b.sessions > 0)
      .sort((a, b) => a.repo.localeCompare(b.repo));
    return json(res, 200, listed);
  }
  // `owner/name`, or `host/owner/name` off GitHub (ADR 40).
  if (parts.length === 3 || parts.length === 4) {
    const repo = parts.slice(1).map(decodeURIComponent).join('/').toLowerCase();
    return json(res, 200, { repo, sessions: board(repo, sessions) });
  }
  return json(res, 404, { error: 'not found' });
}
