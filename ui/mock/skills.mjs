// The user's skills (#403) for the mock runtime: the REST API in docs/api.md under "Skills". A skill from GitHub is
// fetched from a fake `Dodaios/ste80-humanizer`, whose `main` is at one commit and `v5` at another that changes it.

import { randomUUID } from 'node:crypto';

/** `{id, name, description, git?, contents: [{path, content, executable}], created_at, updated_at}` */
const skills = [];

const COMMITS = {
  main: '4f1c2d3e4f5a6b7c8d9e0f1a2b3c4d5e6f7a8b9c',
  v5: '9a8b7c6d5e4f3a2b1c0d9e8f7a6b5c4d3e2f1a0b',
};

const humanizer = (version) => [
  {
    path: 'SKILL.md',
    content: `---\nname: ste80-humanizer\ndescription: Rewrite AI-sounding text so it reads like a careful person wrote it.\nmetadata:\n  version: "${version}"\n---\n\n# STE80 Humanizer\n`,
    executable: false,
  },
  { path: 'scripts/ste_check.py', content: 'print("ok")\n', executable: true },
  ...(version === '5.0.0' ? [{ path: 'references/new.md', content: 'New rules.\n', executable: false }] : []),
];

/** The name and description a SKILL.md's frontmatter gives, or why it gives none, in the runtime's checks' spirit. */
function parse(contents) {
  const md = contents.find((file) => file.path === 'SKILL.md');
  if (!md) return { error: 'A skill needs a SKILL.md.' };
  const front = md.content?.match(/^---\n([\s\S]*?)\n---/);
  if (!front) return { error: 'SKILL.md starts with YAML frontmatter, between `---` lines.' };
  const name = front[1].match(/^name:\s*(.+)$/m)?.[1].trim();
  const description = front[1].match(/^description:\s*(.+)$/m)?.[1].trim();
  if (!name || !/^[a-z0-9]+(-[a-z0-9]+)*$/.test(name) || name.length > 64) return { error: `\`${name ?? ''}\` isn't a skill name.` };
  if (!description) return { error: "SKILL.md's frontmatter needs a `description` of 1 to 1024 characters." };
  return { name, description };
}

const view = (skill) => ({
  id: skill.id,
  name: skill.name,
  description: skill.description,
  ...(skill.git ? { git: skill.git } : {}),
  files: skill.contents.map((file) => ({ path: file.path, size: Buffer.byteLength(file.content ?? ''), executable: !!file.executable })),
  refused: [],
  created_at: skill.created_at,
  updated_at: skill.updated_at,
});

function fetchFake({ repo, path, ref }) {
  if (repo !== 'Dodaios/ste80-humanizer' || (path ?? '') !== '') return { error: `sloppod finds no skill in ${repo}.` };
  const commit = COMMITS[ref || 'main'] ?? Object.values(COMMITS).find((c) => c === ref);
  if (!commit) return { error: `sloppod finds no \`${ref}\` in ${repo}.` };
  return { git: { repo, path: '', commit }, contents: humanizer(commit === COMMITS.v5 ? '5.0.0' : '4.1.0') };
}

function changes(old, now) {
  const paths = [...new Set([...old, ...now].map((file) => file.path))].sort();
  const out = [];
  for (const path of paths) {
    const before = old.find((file) => file.path === path);
    const after = now.find((file) => file.path === path);
    if (before?.content === after?.content && !!before?.executable === !!after?.executable) continue;
    const lines = (file) => (file ? file.content.split('\n').slice(0, -1) : []);
    const patch = [
      `--- ${before ? `a/${path}` : '/dev/null'}`,
      `+++ ${after ? `b/${path}` : '/dev/null'}`,
      `@@ -1,${lines(before).length} +1,${lines(after).length} @@`,
      ...lines(before).map((line) => `-${line}`),
      ...lines(after).map((line) => `+${line}`),
      '',
    ].join('\n');
    out.push({ path, status: !before ? 'added' : !after ? 'removed' : 'changed', patch });
  }
  return out;
}

/** `/api/v1/skills…` */
export async function handleSkills(req, res, parts, { json, readBody }) {
  const method = req.method;
  const store = async (skill, body) => {
    let contents;
    let git;
    if (body.git) {
      const fetched = fetchFake({ ...body.git, ref: body.git.commit });
      if (fetched.error) return json(res, 400, { error: fetched.error });
      ({ contents, git } = fetched);
    } else if (Array.isArray(body.files)) {
      contents = body.files.map((file) => ({ path: file.path, content: file.content ?? '', executable: !!file.executable }));
    } else {
      return json(res, 400, { error: 'A skill is either `files` or `git`.' });
    }
    const parsed = parse(contents);
    if (parsed.error) return json(res, 400, { error: parsed.error });
    if (skills.some((other) => other.name === parsed.name && other !== skill)) {
      return json(res, 409, { error: `You have a skill named \`${parsed.name}\` already.` });
    }
    const now = new Date().toISOString();
    const stored = skill ?? { id: randomUUID(), created_at: now };
    Object.assign(stored, { ...parsed, git, contents, updated_at: now });
    if (!skill) skills.push(stored);
    return json(res, skill ? 200 : 201, view(stored));
  };
  if (parts.length === 1 && method === 'GET') {
    return json(res, 200, [...skills].sort((a, b) => a.name.localeCompare(b.name)).map(view));
  }
  if (parts.length === 1 && method === 'POST') return store(null, await readBody(req));
  if (parts.length === 2 && parts[1] === 'fetch' && method === 'POST') {
    const body = await readBody(req);
    const current = body.skill ? skills.find((skill) => skill.id === body.skill) : null;
    if (body.skill && !current) return json(res, 404, { error: 'not found' });
    const fetched = fetchFake(body);
    if (fetched.error) return json(res, 400, { error: fetched.error });
    const parsed = parse(fetched.contents);
    return json(res, 200, {
      git: fetched.git,
      ...parsed,
      files: view({ contents: fetched.contents }).files,
      skill_md: fetched.contents[0].content,
      ...(current ? { changes: changes(current.contents, fetched.contents) } : {}),
    });
  }
  const skill = skills.find((skill) => skill.id === parts[1]);
  if (!skill) return json(res, 404, { error: 'not found' });
  if (parts.length === 2 && method === 'GET') return json(res, 200, { ...view(skill), contents: skill.contents });
  if (parts.length === 2 && method === 'PUT') return store(skill, await readBody(req));
  if (parts.length === 2 && method === 'DELETE') {
    skills.splice(skills.indexOf(skill), 1);
    res.writeHead(204).end();
    return;
  }
  return json(res, 404, { error: 'not found' });
}

/** A `sloppod.skill.save` proposal's payload for `contents` written by a session, as the runtime prepares it. */
export function proposedSkill(contents, reason) {
  const parsed = parse(contents);
  const current = skills.find((skill) => skill.name === parsed.name);
  return {
    ...parsed,
    reason,
    git: null,
    files: view({ contents }).files,
    contents,
    replaces: current?.id ?? null,
  };
}

/** A skill proposal's detail: what it changes from the user's skill of its name, or every file as added. */
export function proposedSkillDetail(payload) {
  const current = skills.find((skill) => skill.name === payload.name);
  return {
    changes: changes(current?.contents ?? [], payload.contents),
    existing: current ? { id: current.id, git: current.git ?? null } : null,
  };
}

/** Carries out a skill proposal as the user's own save; says why it fails, if it does. */
export function saveProposedSkill(payload) {
  const current = skills.find((skill) => skill.name === payload.name);
  if (payload.replaces ? current?.id !== payload.replaces : current) return { error: `the user's skill ${payload.name} changed since this was proposed` };
  const now = new Date().toISOString();
  const stored = current ?? { id: randomUUID(), created_at: now };
  Object.assign(stored, { name: payload.name, description: payload.description, git: undefined, contents: payload.contents, updated_at: now });
  if (!current) skills.push(stored);
  return { id: stored.id };
}
