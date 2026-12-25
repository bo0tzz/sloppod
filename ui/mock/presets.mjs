// Session presets for the mock runtime: the REST API in docs/api.md under "Presets", with its rules on names,
// templates and tags. Grants are kept as given; the mock checks them when a session starts.

import { randomUUID } from 'node:crypto';

/** The user's presets, as `Preset`. */
export const presets = [];

/** Why a preset is refused, as the runtime does, or null; trims `body` in place. */
function problem(body) {
  const name = typeof body.name === 'string' ? body.name.trim() : '';
  // eslint-disable-next-line no-control-regex
  if (!name || name.length > 80 || /[\u0000-\u001f\u007f]/.test(name)) {
    return "a preset's name is 1 to 80 characters, without control characters";
  }
  body.name = name;
  body.template = typeof body.template === 'string' ? body.template.trim() : '';
  if (body.template.length > 32 * 1024) return "a preset's first message is at most 32 KiB";
  const tags = [];
  for (const tag of body.tags ?? []) {
    const trimmed = String(tag).trim();
    if (!trimmed || trimmed.length > 140) return 'a tag name is 1 to 140 characters';
    if (trimmed.includes(',')) return `a preset's tag has no comma: ${trimmed}`;
    if (!tags.some((t) => t.toLowerCase() === trimmed.toLowerCase())) tags.push(trimmed);
  }
  if (tags.length > 20) return 'a preset has at most 20 tags';
  body.tags = tags;
  if (!Array.isArray(body.grants ?? [])) return 'grants is a list';
  return null;
}

const taken = (name, except) => presets.some((p) => p.id !== except && p.name.toLowerCase() === name.toLowerCase());

const shaped = (body) => ({
  name: body.name,
  ...(body.agent ? { agent: body.agent } : {}),
  ...(body.model?.trim() ? { model: body.model.trim() } : {}),
  grants: body.grants ?? [],
  tags: body.tags,
  template: body.template,
});

/** `/api/v1/presets…` */
export async function handlePresets(req, res, parts, { json, readBody }) {
  const method = req.method;
  if (parts.length === 1 && method === 'GET') {
    return json(res, 200, [...presets].sort((a, b) => a.name.toLowerCase().localeCompare(b.name.toLowerCase())));
  }
  if (parts.length === 1 && method === 'POST') {
    const body = await readBody(req);
    const why = problem(body);
    if (why) return json(res, 400, { error: why });
    if (taken(body.name)) return json(res, 409, { error: `you have a preset called ${body.name}` });
    if (presets.length >= 50) return json(res, 400, { error: 'you can have at most 50 presets' });
    const now = new Date().toISOString();
    const preset = { id: randomUUID(), ...shaped(body), created_at: now, updated_at: now };
    presets.push(preset);
    return json(res, 201, preset);
  }
  const index = presets.findIndex((p) => p.id === parts[1]);
  if (parts.length !== 2 || index < 0) return json(res, 404, { error: 'not found' });
  if (method === 'GET') return json(res, 200, presets[index]);
  if (method === 'PUT') {
    const body = await readBody(req);
    const why = problem(body);
    if (why) return json(res, 400, { error: why });
    if (taken(body.name, parts[1])) return json(res, 409, { error: `you have a preset called ${body.name}` });
    const { id, created_at } = presets[index];
    presets[index] = { id, ...shaped(body), created_at, updated_at: new Date().toISOString() };
    return json(res, 200, presets[index]);
  }
  if (method === 'DELETE') {
    presets.splice(index, 1);
    res.writeHead(204).end();
    return;
  }
  return json(res, 405, { error: 'method not allowed' });
}
