// Tags (ADR 31) for the mock runtime: the user's labels for sessions, applied by repository rules as the runtime's
// `tag_session_repo` does, and the REST API in docs/api.md under "Tags".

import { randomUUID } from 'node:crypto';

/** `{id, name, rules, instructions, created_at}`, the user's tags. */
export const tags = [];

const matches = (rule, repo) =>
  new RegExp(`^${rule.split('*').map((part) => part.replace(/[.*+?^${}()|[\]\\]/g, '\\$&')).join('.*')}$`, 'i').test(repo);

const byName = (name) => tags.find((tag) => tag.name.toLowerCase() === name.toLowerCase());

/** Why a name is refused, as the runtime does, or null. */
function nameProblem(name) {
  if (typeof name !== 'string' || !name.trim() || name.trim().length > 140) return 'a tag name is 1 to 140 characters';
  // eslint-disable-next-line no-control-regex
  if (/[\u0000-\u001f\u007f]/.test(name)) return "a tag name can't have control characters";
  return null;
}

function checkRules(rules) {
  if (rules === undefined) return { rules: [] };
  if (!Array.isArray(rules) || rules.length > 50) return { error: 'a tag has at most 50 rules' };
  const checked = [];
  for (const rule of rules) {
    const lower = String(rule).trim().toLowerCase();
    if (!/^[a-z0-9*-]{1,100}\/[a-z0-9._*-]{1,100}$/.test(lower)) return { error: `${rule} isn't a repository pattern, owner/name with * for any run` };
    if (!checked.includes(lower)) checked.push(lower);
  }
  return { rules: checked };
}

/**
 * Tags a work session granted a repository it never held before: with every tag whose rule matches, or with a tag
 * named after the repository, made then (or given the rule, if a tag has its name). Says whether its tags changed.
 */
export function tagSessionRepo(session, repo) {
  if (session.data.kind !== 'work') return false;
  session.heldRepos ??= new Set();
  if (session.heldRepos.has(repo.toLowerCase())) return false;
  session.heldRepos.add(repo.toLowerCase());
  let matching = tags.filter((tag) => tag.rules.some((rule) => matches(rule, repo)));
  if (matching.length === 0) {
    let tag = byName(repo);
    if (tag) tag.rules = [...tag.rules, repo.toLowerCase()];
    else tags.push((tag = { id: randomUUID(), name: repo, rules: [repo.toLowerCase()], instructions: null, created_at: new Date().toISOString() }));
    matching = [tag];
  }
  const before = session.data.tags.length;
  for (const tag of matching) {
    if (!session.data.tags.some((on) => on.id === tag.id)) session.data.tags.push({ id: tag.id, name: tag.name });
  }
  return session.data.tags.length !== before;
}

/** Instructions as they're kept: trimmed, `null` for none. */
const instructionsOf = (text) => (typeof text === 'string' && text.trim()) || null;

/** `/api/v1/tags…`; `sessions` the mock's sessions, each one whose tags change pushed to the UIs. */
export async function handleTags(req, res, parts, { json, readBody, sessions }) {
  const method = req.method;
  const carrying = (id) => [...sessions.values()].filter((session) => session.data.tags.some((tag) => tag.id === id));
  const view = (tag) => ({ ...tag, sessions: carrying(tag.id).filter((session) => !session.data.deleted_at).length });
  if (parts.length === 1 && method === 'GET') {
    return json(res, 200, [...tags].sort((a, b) => a.name.localeCompare(b.name)).map(view));
  }
  if (parts.length === 1 && method === 'POST') {
    const body = await readBody(req);
    const problem = nameProblem(body.name);
    if (problem) return json(res, 400, { error: problem });
    const checked = checkRules(body.rules);
    if (checked.error) return json(res, 400, { error: checked.error });
    if (byName(body.name.trim())) return json(res, 409, { error: `you have a tag called ${body.name.trim()}` });
    const tag = { id: randomUUID(), name: body.name.trim(), rules: checked.rules, instructions: instructionsOf(body.instructions), created_at: new Date().toISOString() };
    tags.push(tag);
    return json(res, 201, view(tag));
  }
  const tag = tags.find((tag) => tag.id === parts[1]);
  if (!tag) return json(res, 404, { error: 'tag not found' });
  if (parts.length === 2 && method === 'PATCH') {
    const body = await readBody(req);
    if (body.name !== undefined) {
      const problem = nameProblem(body.name);
      if (problem) return json(res, 400, { error: problem });
      const other = byName(body.name.trim());
      if (other && other.id !== tag.id) return json(res, 409, { error: `you have a tag called ${body.name.trim()}` });
    }
    const checked = body.rules === undefined ? null : checkRules(body.rules);
    if (checked?.error) return json(res, 400, { error: checked.error });
    if (body.name !== undefined) tag.name = body.name.trim();
    if (checked) tag.rules = checked.rules;
    if (body.instructions !== undefined) tag.instructions = instructionsOf(body.instructions);
    for (const session of carrying(tag.id)) {
      session.data.tags = session.data.tags.map((on) => (on.id === tag.id ? { id: tag.id, name: tag.name } : on));
      session.push();
    }
    return json(res, 200, view(tag));
  }
  if (parts.length === 2 && method === 'DELETE') {
    tags.splice(tags.indexOf(tag), 1);
    for (const session of carrying(tag.id)) {
      session.data.tags = session.data.tags.filter((on) => on.id !== tag.id);
      session.push();
    }
    res.writeHead(204).end();
    return;
  }
  if (parts.length === 3 && parts[2] === 'merge' && method === 'POST') {
    const body = await readBody(req);
    const into = tags.find((other) => other.id === body.into);
    if (!into) return json(res, 404, { error: 'tag not found' });
    if (into === tag) return json(res, 400, { error: "a tag can't be merged into itself" });
    const instructions = [into.instructions, tag.instructions].filter(Boolean).join('\n\n') || null;
    if (instructions && Buffer.byteLength(instructions) > 32 * 1024) return json(res, 400, { error: 'together their instructions are over 32 KiB; shorten one first' });
    into.rules = [...new Set([...into.rules, ...tag.rules])].sort();
    into.instructions = instructions;
    tags.splice(tags.indexOf(tag), 1);
    for (const session of carrying(tag.id)) {
      const kept = session.data.tags.some((on) => on.id === into.id);
      session.data.tags = kept
        ? session.data.tags.filter((on) => on.id !== tag.id)
        : session.data.tags.map((on) => (on.id === tag.id ? { id: into.id, name: into.name } : on));
      session.push();
    }
    return json(res, 200, view(into));
  }
  return json(res, 404, { error: 'not found' });
}

/** `/api/v1/sessions/{id}/tags…` for one session. */
export async function handleSessionTags(req, res, parts, session, { json, readBody }) {
  if (parts.length === 3 && req.method === 'POST') {
    const body = await readBody(req);
    const problem = nameProblem(body.name);
    if (problem) return json(res, 400, { error: problem });
    let tag = byName(body.name.trim());
    if (!tag) tags.push((tag = { id: randomUUID(), name: body.name.trim(), rules: [], instructions: null, created_at: new Date().toISOString() }));
    if (!session.data.tags.some((on) => on.id === tag.id)) {
      session.data.tags.push({ id: tag.id, name: tag.name });
      session.push();
    }
    return json(res, 200, session.data);
  }
  if (parts.length === 4 && req.method === 'DELETE') {
    if (!session.data.tags.some((on) => on.id === parts[3])) return json(res, 404, { error: "the session doesn't carry that tag" });
    session.data.tags = session.data.tags.filter((on) => on.id !== parts[3]);
    session.push();
    return json(res, 200, session.data);
  }
  return json(res, 404, { error: 'not found' });
}

/**
 * Carries out an approved `sloppod.tag.create`: makes the tag, a name only, and puts it on the session, or uses the
 * user's tag by that name if they made one meanwhile. Returns what the agent is told.
 */
export function createTagOnSession(session, name) {
  let tag = byName(name);
  const made = !tag;
  if (made) tags.push((tag = { id: randomUUID(), name, rules: [], instructions: null, created_at: new Date().toISOString() }));
  if (!session.data.tags.some((on) => on.id === tag.id)) session.data.tags.push({ id: tag.id, name: tag.name });
  return made
    ? `The tag ${name} is created, and the session is tagged with it.`
    : `The owner made a tag ${tag.name} meanwhile; the session is tagged with it.`;
}
