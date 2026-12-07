// Tags (ADR 31) for the mock runtime: the user's labels for sessions, applied by repository rules as the runtime's
// `tag_session_repo` does, and the REST API in docs/api.md under "Tags".

import { randomUUID } from 'node:crypto';

/** `{id, name, rules, created_at}`, the user's tags. */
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
    else tags.push((tag = { id: randomUUID(), name: repo, rules: [repo.toLowerCase()], created_at: new Date().toISOString() }));
    matching = [tag];
  }
  const before = session.data.tags.length;
  for (const tag of matching) {
    if (!session.data.tags.some((on) => on.id === tag.id)) session.data.tags.push({ id: tag.id, name: tag.name });
  }
  return session.data.tags.length !== before;
}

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
    const tag = { id: randomUUID(), name: body.name.trim(), rules: checked.rules, created_at: new Date().toISOString() };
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
    into.rules = [...new Set([...into.rules, ...tag.rules])].sort();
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
    if (!tag) tags.push((tag = { id: randomUUID(), name: body.name.trim(), rules: [], created_at: new Date().toISOString() }));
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

/** The user's tags `prompt` names as words of their own, whatever the case, at most 20, as the runtime's `named_tags`:
 * not those the rules give a session for `repo`. */
export function namedTags(prompt, repo) {
  const text = prompt.toLowerCase();
  const matching = repo ? tags.filter((tag) => tag.rules.some((rule) => matches(rule, repo))) : [];
  const byRules = repo ? (matching.length > 0 ? matching : [byName(repo)].filter(Boolean)) : [];
  const inWord = (c) => c !== undefined && /[\p{L}\p{N}_-]/u.test(c);
  return tags
    .filter((tag) => !byRules.includes(tag))
    .map((tag) => tag.name)
    .filter((name) => {
      const wanted = name.toLowerCase();
      for (let at = text.indexOf(wanted); at >= 0; at = text.indexOf(wanted, at + 1)) {
        if (!inWord(text[at - 1]) && !inWord(text[at + wanted.length])) return true;
      }
      return false;
    })
    .slice(0, 20);
}

/** Puts the tag called `name` on a session, making it if the user has none by that name. */
export function addSessionTag(session, name) {
  let tag = byName(name.trim());
  if (!tag) tags.push((tag = { id: randomUUID(), name: name.trim(), rules: [], created_at: new Date().toISOString() }));
  if (!session.data.tags.some((on) => on.id === tag.id)) session.data.tags.push({ id: tag.id, name: tag.name });
}
