// The runtime's work graphs (ADR 30, `docs/api.md` "Work"), in memory: graphs, items, edges, links and their history,
// with the rules of `crates/work/src/rules.rs` (what settles an item, which moves by hand are refused, what's ready) and undo.
import { randomUUID } from 'node:crypto';

const now = () => new Date().toISOString();
const settled = (state) => state === 'done' || state === 'dropped';

/** The user's work graphs. The first is the one stage 2's grants tests pick. */
export const workGraphs = [{ id: '0192f000-0000-7000-8000-000000000001', name: 'sloppod', created_at: '2026-10-29T10:00:00Z' }];
const items = new Map();
/** `blocks` edges: [blocker, blocked, delay in seconds or null]. */
let edges = [];
const links = new Map();
const events = [];
/** Autopilot settings by graph, and every run (ADR 32). */
const autopilotSettings = new Map();
const autopilotRuns = [];
/** What each graph's items cost (ADR 37), as `/_mock/costs` sets them; a graph with none set has no query API. */
const graphCosts = new Map();
/** A run before its digest (#137) and the quota it kept: none of it. */
const NO_DIGEST = { quota_at_start: null, quota_at_stop: null, digest_session: null, digest: null, digest_at: null, digest_error: null };

const graphItems = (graph) => [...items.values()].filter((item) => item.graph_id === graph);
const children = (id) => [...items.values()].filter((item) => item.parent_id === id);
const itemLinks = (id) => [...links.values()].filter((link) => link.item_id === id);

function ancestors(id) {
  const chain = [];
  let at = items.get(id)?.parent_id;
  while (at && !chain.includes(at)) {
    chain.push(at);
    at = items.get(at)?.parent_id;
  }
  return chain;
}

/** What has to finish before an item can: what blocks it or an item it's part of, and its parts. */
function waitsOn(id, edgeList = edges, parentOf = (i) => items.get(i)?.parent_id) {
  const chain = [id];
  for (let at = parentOf(id); at && !chain.includes(at); at = parentOf(at)) chain.push(at);
  return [
    ...edgeList.filter(([, blocked]) => chain.includes(blocked)).map(([blocker]) => blocker),
    ...[...items.values()].filter((item) => parentOf(item.id) === id).map((item) => item.id),
  ];
}

function deadlocked(edgeList, parentOf) {
  const colour = new Map();
  const visit = (id) => {
    if (colour.get(id) === 'grey') return true;
    if (colour.get(id) === 'black') return false;
    colour.set(id, 'grey');
    for (const next of waitsOn(id, edgeList, parentOf)) if (visit(next)) return true;
    colour.set(id, 'black');
    return false;
  };
  return [...items.keys()].some((id) => visit(id));
}

const completing = (id) => itemLinks(id).filter((l) => l.role === 'completes' && l.status !== 'abandoned');
function finished(id) {
  if (!children(id).every((child) => settled(child.state))) return false;
  const counting = completing(id);
  if (counting.length === 0) return children(id).length > 0;
  return counting.every((l) => l.status === 'finished');
}
const workedOn = (id) =>
  itemLinks(id).some(
    (l) => l.status === 'open' && (l.kind === 'session' || (l.role === 'completes' && ['pull_request', 'proposal'].includes(l.kind))),
  );

function settle(id) {
  const item = items.get(id);
  if (item.state === 'dropped') return 'dropped';
  if (finished(id)) return 'done';
  if (workedOn(id)) return 'active';
  const followsLinks = completing(id).length > 0 || children(id).length > 0;
  if ((item.state === 'done' || item.state === 'active') && item.by_rules) return 'open';
  if (item.state === 'done' && followsLinks) return 'open';
  return item.state;
}

function refuseMove(id, to) {
  const item = items.get(id);
  if (item.state === to || to === 'dropped' || item.state === 'dropped') return null;
  const unfinished = children(id).filter((child) => !settled(child.state)).length;
  if (to === 'done' && unfinished > 0) return `${unfinished} of its parts aren't done or dropped yet`;
  if (to === 'done' && completing(id).length > 0) return "it's done when its completing links are finished; change those, or the link's role";
  if ((to === 'open' || to === 'active') && finished(id)) return "what's linked to it is finished, so it's done; reopen a link or add a part instead";
  if (to === 'open' && workedOn(id)) return 'a session or an open pull request is working on it';
  return null;
}

function record(graph, item, actor, kind, before, after, undoes = null, automatic = false) {
  const event = { id: randomUUID(), graph_id: graph, item_id: item, actor, session_id: null, kind, before, after, automatic, undoes, at: now() };
  events.push(event);
  return event;
}

function setMark(graph, id, actor, to) {
  const item = items.get(id);
  if (item.unattended === to) return;
  record(graph, id, actor, 'unattended', { unattended: item.unattended }, { unattended: to });
  item.unattended = to;
}

function setState(id, state, byRules) {
  const item = items.get(id);
  if (item.state !== state) item.settled_at = settled(state) ? now() : null;
  item.state = state;
  item.by_rules = byRules;
  item.updated_at = now();
}

function settleFrom(graph, actor, ids) {
  for (const start of ids) {
    for (const id of [start, ...ancestors(start)]) {
      if (!items.has(id)) continue;
      const was = items.get(id).state;
      const to = settle(id);
      if (to !== was) {
        setState(id, to, true);
        record(graph, id, actor, 'state', { state: was }, { state: to }, null, true);
      }
    }
  }
  for (const item of graphItems(graph)) if (item.state === 'done') clearWrapUp(graph, item.id, actor);
}

/** Clears an item's wrap-up: a session has linked it again, or it's done. */
function clearWrapUp(graph, id, actor) {
  const item = items.get(id);
  if (!item.wrapped_up) return;
  record(graph, id, actor, 'wrap_up', { wrapped_up: item.wrapped_up, link: null }, { wrapped_up: null, link: null }, null, true);
  item.wrapped_up = null;
}

/** A rank right after `after` among `parent`'s parts (`null`: first, `undefined`: last). */
function place(graph, parent, moving, after) {
  const siblings = graphItems(graph)
    .filter((item) => item.parent_id === parent && item.id !== moving)
    .sort((a, b) => a.rank - b.rank);
  let index = siblings.length;
  if (after === null) index = 0;
  else if (after !== undefined) {
    const at = siblings.findIndex((item) => item.id === after);
    if (at < 0) throw [400, '`after` names an item that isn\'t among its new siblings'];
    index = at + 1;
  }
  const before = siblings[index - 1]?.rank;
  const next = siblings[index]?.rank;
  if (before === undefined && next === undefined) return 1;
  if (next === undefined) return Math.floor(before) + 1;
  if (before === undefined) return Math.ceil(next) - 1;
  return before + (next - before) / 2;
}

function view(item) {
  const { by_rules: _, ...rest } = item;
  return {
    ...rest,
    links: itemLinks(item.id),
    blocks: edges.filter(([blocker]) => blocker === item.id).map(([, blocked]) => blocked),
    blocked_by: edges.filter(([, blocked]) => blocked === item.id).map(([blocker]) => blocker),
    delays: Object.fromEntries(edges.filter(([, blocked, delay]) => blocked === item.id && delay).map(([blocker, , delay]) => [blocker, delay])),
    waits_until: waitsUntil(item.id),
  };
}

/** When an item's own time blockers let it go: its date, and each done delayed blocker's done time plus the delay. */
function timeBlockedUntil(id) {
  const times = [items.get(id)?.blocked_until, ...edges
    .filter(([b, x, delay]) => x === id && delay && items.get(b)?.state === 'done' && items.get(b)?.settled_at)
    .map(([b, , delay]) => new Date(Date.parse(items.get(b).settled_at) + delay * 1000).toISOString())];
  return times.filter(Boolean).sort().at(-1) ?? null;
}

/** When the time blockers holding an item now, its own or its ancestors', let it go (`rules::Graph::waits_until`). */
function waitsUntil(id) {
  const latest = [id, ...ancestors(id)].map(timeBlockedUntil).filter(Boolean).sort().at(-1);
  return latest && Date.parse(latest) > Date.now() ? latest : null;
}

function rankPath(id) {
  return [...ancestors(id).reverse(), id].map((at) => items.get(at).rank);
}

/** What has to be done before `target` is, not done or dropped, in the frontier's order (`autopilot/needs`). */
function needs(graph, target) {
  const item = items.get(target);
  if (item?.graph_id !== graph || settled(item.state)) return [];
  const seen = new Set([target]);
  for (const pending = [target]; pending.length > 0; ) {
    for (const next of waitsOn(pending.pop())) {
      if (!seen.has(next)) {
        seen.add(next);
        pending.push(next);
      }
    }
  }
  return [...seen]
    .map((id) => items.get(id))
    .filter((i) => !settled(i.state))
    .sort((a, b) => {
      const [x, y] = [rankPath(a.id), rankPath(b.id)];
      for (let i = 0; i < Math.min(x.length, y.length); i++) if (x[i] !== y[i]) return x[i] - y[i];
      return x.length - y.length || a.id.localeCompare(b.id);
    });
}

function frontier(graph) {
  const blocked = (id) =>
    waitsUntil(id) !== null || [id, ...ancestors(id)].some((at) => edges.some(([b, x]) => x === at && !settled(items.get(b)?.state)));
  return graphItems(graph)
    .filter((item) => item.state === 'open')
    .filter((item) => children(item.id).every((child) => settled(child.state)))
    .filter((item) => ancestors(item.id).every((a) => !settled(items.get(a).state)))
    .filter((item) => !blocked(item.id))
    .sort((a, b) => {
      const [x, y] = [rankPath(a.id), rankPath(b.id)];
      for (let i = 0; i < Math.min(x.length, y.length); i++) if (x[i] !== y[i]) return x[i] - y[i];
      return x.length - y.length || a.id.localeCompare(b.id);
    });
}

function checkTarget(kind, target) {
  if (kind === 'issue' || kind === 'pull_request') {
    if (!/^(?:[a-z0-9-]+(?:\.[a-z0-9-]+)+\/)?[A-Za-z0-9_.-]{1,40}\/[A-Za-z0-9._-]{1,100}#[1-9]\d*$/.test(target))
      throw [400, 'an issue or pull request is named owner/repo#number, or host/owner/repo#number off GitHub'];
    return target;
  }
  if (kind === 'session' || kind === 'proposal') {
    if (!/^[0-9a-f-]{36}$/i.test(target)) throw [400, 'a session or proposal is named by its id'];
    return target.toLowerCase();
  }
  throw [400, '`kind` is issue, pull_request, session or proposal'];
}

const same = (a, b) => JSON.stringify(a) === JSON.stringify(b);

/** Handles `/api/v1/work/…`; `user` is who asks. */
export async function handleWork(req, res, parts, { json, readBody, user, accounts }) {
  const method = req.method;
  const actor = user;
  try {
    const out = await route();
    if (out === undefined) return json(res, 404, { error: 'not found' });
    const [status, body] = out;
    if (status === 204) {
      res.writeHead(204);
      return res.end();
    }
    return json(res, status, body);
  } catch (e) {
    if (Array.isArray(e)) return json(res, e[0], { error: e[1] });
    throw e;
  }

  async function route() {
    const [, collection, id, sub, other] = parts;
    if (collection === 'autopilot' && id === 'runs' && other === 'stop' && method === 'POST') {
      const run = autopilotRuns.find((r) => r.id === sub);
      if (!run) return;
      if (run.stopped_at) throw [409, 'the run has stopped already'];
      const { sessions } = await readBody(req);
      if (sessions === 'wrap_up') {
        // It drains now and ends 20 minutes on, its sessions wrapped up.
        run.stop_requested_at ??= now();
        run.stop_reason = 'stopped';
        run.ends_at = new Date(Math.min(Date.parse(run.ends_at), Date.now() + 20 * 60_000)).toISOString();
        return [200, run];
      }
      run.stopped_at = now();
      run.stop_reason = 'stopped';
      run.released = sessions === 'finish';
      return [200, run];
    }
    if (collection === 'graphs') {
      if (!id) {
        if (method === 'GET') return [200, workGraphs.map(listedGraph)];
        if (method === 'POST') {
          const name = String((await readBody(req)).name ?? '').trim();
          if (!name || name.length > 100) throw [400, "a graph's name is 1 to 100 characters"];
          if (workGraphs.some((g) => g.name === name)) throw [409, `you have a graph called ${name} already`];
          const graph = { id: randomUUID(), name, created_at: now() };
          workGraphs.push(graph);
          return [201, graph];
        }
        return;
      }
      const graph = workGraphs.find((g) => g.id === id);
      if (!graph) return;
      if (!sub) {
        if (method === 'GET') return [200, { ...graph, items: graphItems(id).sort((a, b) => a.rank - b.rank).map(view) }];
        if (method === 'PATCH') {
          const name = String((await readBody(req)).name ?? '').trim();
          if (!name || name.length > 100) throw [400, "a graph's name is 1 to 100 characters"];
          if (workGraphs.some((g) => g.id !== id && g.name === name)) throw [409, `you have a graph called ${name} already`];
          record(id, null, actor, 'rename', { name: graph.name }, { name });
          graph.name = name;
          return [200, graph];
        }
        if (method === 'DELETE') {
          if (autopilotRuns.some((r) => r.graph_id === id && !r.stopped_at)) {
            throw [409, 'an autopilot run is going on this graph: stop it before deleting the graph'];
          }
          // Its items, edges, links, history and autopilot go with it, as the database's cascades take them.
          const gone = new Set(graphItems(id).map((item) => item.id));
          for (const item of gone) items.delete(item);
          edges = edges.filter(([from, to]) => !gone.has(from) && !gone.has(to));
          for (const [linkId, link] of links) if (gone.has(link.item_id)) links.delete(linkId);
          events.splice(0, events.length, ...events.filter((e) => e.graph_id !== id));
          autopilotRuns.splice(0, autopilotRuns.length, ...autopilotRuns.filter((r) => r.graph_id !== id));
          autopilotSettings.delete(id);
          workGraphs.splice(workGraphs.indexOf(graph), 1);
          return [204];
        }
        return;
      }
      if (sub === 'autopilot') return autopilotRoute(id, other, parts[5]);
      if (sub === 'frontier' && method === 'GET') return [200, frontier(id).map(view)];
      if (sub === 'costs' && method === 'GET') {
        const none = { available: false, costed: 0, enough: false, least: 10, spread: null, account: null, window_per_dollar: null, items: {} };
        return [200, graphCosts.get(id) ?? none];
      }
      if (sub === 'history' && method === 'GET') return [200, events.filter((e) => e.graph_id === id)];
      if (sub === 'items' && method === 'POST') {
        const body = await readBody(req);
        const title = String(body.title ?? '').trim();
        if (!title || title.length > 200) throw [400, 'a title is 1 to 200 characters'];
        const parent = body.parent_id ?? null;
        if (parent && items.get(parent)?.graph_id !== id) throw [400, "parent_id isn't an item in this graph"];
        const item = {
          id: randomUUID(),
          graph_id: id,
          parent_id: parent,
          title,
          description: String(body.description ?? '').trim(),
          state: 'open',
          rank: place(id, parent, null, 'after' in body ? body.after : undefined),
          unattended: false,
          wrapped_up: null,
          blocked_until: null,
          settled_at: null,
          by_rules: false,
          created_at: now(),
          updated_at: now(),
        };
        items.set(item.id, item);
        record(id, item.id, actor, 'create', null, { title, description: item.description, parent_id: parent, rank: item.rank });
        settleFrom(id, actor, [item.id]);
        return [201, view(item)];
      }
      return;
    }
    if (collection === 'items') {
      const item = items.get(id);
      if (!item || !workGraphs.some((g) => g.id === item.graph_id)) return;
      const graph = item.graph_id;
      if (!sub) {
        if (method === 'GET') return [200, view(item)];
        if (method === 'PATCH') {
          const body = await readBody(req);
          const before = { title: item.title, description: item.description };
          const after = { title: body.title?.trim() ?? item.title, description: body.description?.trim() ?? item.description };
          if (!after.title) throw [400, 'a title is 1 to 200 characters'];
          if (!same(before, after)) {
            Object.assign(item, after, { updated_at: now() });
            record(graph, id, actor, 'edit', before, after);
          }
          // A new description clears the mark unless the same edit sets it.
          setMark(graph, id, actor, body.unattended ?? (item.unattended && before.description === after.description));
          return [200, view(item)];
        }
        return;
      }
      if (sub === 'state' && method === 'POST') {
        const to = (await readBody(req)).state;
        if (!['open', 'active', 'done', 'dropped'].includes(to)) throw [400, '`state` is open, active, done or dropped'];
        const why = refuseMove(id, to);
        if (why) throw [409, why];
        if (item.state !== to) {
          const was = item.state;
          setState(id, to, false);
          record(graph, id, actor, 'state', { state: was }, { state: to });
          settleFrom(graph, actor, [id]);
        }
        return [200, view(item)];
      }
      if (sub === 'move' && method === 'POST') {
        const body = await readBody(req);
        const parent = 'parent_id' in body ? body.parent_id : item.parent_id;
        if (parent && parent !== item.parent_id) {
          if (items.get(parent)?.graph_id !== graph) throw [400, "parent_id isn't an item in this graph"];
          if (parent === id || ancestors(parent).includes(id)) throw [409, "an item can't be part of itself or of one of its parts"];
          const parentOf = (i) => (i === id ? parent : items.get(i)?.parent_id);
          if (deadlocked(edges, parentOf)) throw [409, 'that would close a cycle'];
        }
        const rank = place(graph, parent, id, 'after' in body ? body.after : undefined);
        const before = { parent_id: item.parent_id, rank: item.rank };
        const oldParent = item.parent_id;
        Object.assign(item, { parent_id: parent, rank, updated_at: now() });
        record(graph, id, actor, 'move', before, { parent_id: parent, rank });
        settleFrom(graph, actor, [id, ...(oldParent ? [oldParent] : [])]);
        return [200, view(item)];
      }
      if (sub === 'blocks' && method === 'POST' && !other) {
        const body = await readBody(req);
        const blocked = body.item;
        const delay = body.delay ?? null;
        if (delay !== null && (delay < 60 || delay > 366 * 86_400)) throw [400, 'a delay is at least a minute and at most a year'];
        if (items.get(blocked)?.graph_id !== graph) throw [400, "the item to block isn't in this graph"];
        if (blocked === id) throw [409, "an item can't block itself"];
        const edge = edges.find(([b, x]) => b === id && x === blocked);
        if (!edge) {
          if (deadlocked([...edges, [id, blocked]])) throw [409, 'that would close a cycle: the blocker already waits on the item it would block, or on what blocks it'];
          edges.push([id, blocked, delay]);
          record(graph, blocked, actor, 'block', null, { blocker: id, blocked, delay });
        } else if ((edge[2] ?? null) !== delay) {
          record(graph, blocked, actor, 'block', { blocker: id, blocked, delay: edge[2] ?? null }, { blocker: id, blocked, delay });
          edge[2] = delay;
        }
        return [200, view(item)];
      }
      if (sub === 'blocks' && method === 'DELETE' && other) {
        const edge = edges.find(([b, x]) => b === id && x === other);
        if (!edge) return;
        edges = edges.filter((e) => e !== edge);
        record(graph, other, actor, 'unblock', { blocker: id, blocked: other, delay: edge[2] ?? null }, null);
        return [200, view(item)];
      }
      if (sub === 'until' && method === 'POST') {
        const until = (await readBody(req)).until ?? null;
        if (until !== null && Date.parse(until) <= Date.now()) throw [400, 'that time has passed already'];
        if (until !== item.blocked_until) {
          record(graph, id, actor, 'until', { blocked_until: item.blocked_until }, { blocked_until: until });
          Object.assign(item, { blocked_until: until, updated_at: now() });
        }
        return [200, view(item)];
      }
      if (sub === 'links' && method === 'POST') {
        const body = await readBody(req);
        const target = checkTarget(body.kind, String(body.target ?? '').trim());
        if (!['completes', 'related'].includes(body.role)) throw [400, '`role` is completes or related'];
        if (itemLinks(id).some((l) => l.kind === body.kind && l.target === target)) throw [409, `the item already links ${body.kind} ${target}`];
        const link = { id: randomUUID(), item_id: id, kind: body.kind, target, role: body.role, status: 'open', created_at: now() };
        // The mock has no bot on any Forgejo, so one there isn't followed (ADR 40); the runtime says so at its next poll.
        const repo = target.split('#')[0];
        if (repo.split('/').length === 3)
          link.unfollowed = `no bot's token of yours on its Forgejo reaches ${repo}, so sloppod doesn't follow it: add one under Settings, or set its status by hand`;
        links.set(link.id, link);
        record(graph, id, actor, 'link', null, link);
        if (link.kind === 'session') clearWrapUp(graph, id, actor);
        settleFrom(graph, actor, [id]);
        return [201, link];
      }
      if (sub === 'history' && method === 'GET') {
        return [200, events.filter((e) => e.item_id === id || ((e.kind === 'block' || e.kind === 'unblock') && (e.after ?? e.before)?.blocker === id))];
      }
      return;
    }
    if (collection === 'links') {
      const link = links.get(id);
      if (!link) return;
      const graph = items.get(link.item_id).graph_id;
      if (method === 'PATCH') {
        const status = (await readBody(req)).status;
        if (!['open', 'finished', 'abandoned'].includes(status)) throw [400, '`status` is open, finished or abandoned'];
        if (link.status !== status) {
          record(graph, link.item_id, actor, 'link_status', { link: id, status: link.status }, { link: id, status });
          link.status = status;
          settleFrom(graph, actor, [link.item_id]);
        }
        return [200, link];
      }
      if (method === 'DELETE') {
        links.delete(id);
        record(graph, link.item_id, actor, 'unlink', { ...link }, null);
        settleFrom(graph, actor, [link.item_id]);
        return [204];
      }
      return;
    }
    if (collection === 'events' && sub === 'undo' && method === 'POST') {
      const event = events.find((e) => e.id === id);
      if (!event) return;
      if (event.automatic) throw [409, "the rules made that change, from the item's links and parts; change those instead"];
      if (events.some((e) => e.undoes === id)) throw [409, 'that change has been undone already'];
      return [201, undo(event)];
    }
  }

  /** The windows a run on `account` can end at: every five hours from the running window's reset, or from now. */
  function windowsOf(account) {
    const { credentials, quotas } = accounts();
    if (credentials.find((c) => c.id === account)?.kind !== 'claude') return null;
    const windows = quotas.find((q) => q.credential_id === account)?.windows ?? [];
    const reset = (name) => windows.find((w) => w.window === name)?.resets_at ?? null;
    const running = reset('five_hour') && Date.parse(reset('five_hour')) > Date.now() ? Date.parse(reset('five_hour')) : null;
    const first = running ?? Date.now() + 5 * 3600_000;
    const boundaries = Array.from({ length: 12 }, (_, k) => new Date(first + k * 5 * 3600_000).toISOString());
    const weekly = reset('seven_day');
    const left = 1 - (windows.find((w) => w.window === 'seven_day')?.utilization ?? 0);
    // The held resets' expiries, each time once, more than 21 minutes away and within a week; no estimate.
    const expiries = new Map();
    for (const reset of quotas.find((q) => q.credential_id === account)?.banked_resets?.resets ?? []) {
      const at = reset.expires_at && Date.parse(reset.expires_at);
      if (!at || at <= Date.now() + 21 * 60_000 || at > Date.now() + 7 * 24 * 3600_000) continue;
      const key = new Date(at).toISOString();
      expiries.set(key, (expiries.get(key) ?? 0) + reset.count);
    }
    const reset_expiries = [...expiries].sort(([a], [b]) => Date.parse(a) - Date.parse(b)).map(([at, count]) => ({ at, count, caps: null }));
    return { boundaries, weekly_reset: weekly, reset_expiries, metrics_query: true, projection: projectionOf(boundaries, weekly, left) };
  }

  /**
   * What a run could use of the week by each boundary, as `pace::windows` projects it, with fixed rates: a session 1% of
   * the week an hour, other use none, each window 5% of the week at most, and no need to go by.
   */
  function projectionOf(boundaries, weeklyReset, left) {
    const slots = 2;
    const caps = boundaries.map((at, index) => {
      if (weeklyReset && Date.parse(at) > Date.parse(weeklyReset)) return null;
      const windows = (index + 1) * 0.05;
      const week = left;
      return { windows, week, work: null, binding: week < windows ? 'week' : 'windows' };
    });
    return { left, caps, slots, ready: 1, rate_per_session: 0.01, other_use_per_hour: 0, need: null };
  }

  /** A graph's autopilot (ADR 32): its settings and runs. Runs start no sessions here. */
  async function autopilotRoute(graph, rest, item) {
    const settings = autopilotSettings.get(graph) ?? { graph_id: graph, account: null, slots: 2, model: null, grants: [], excluded_paths: ['docs/adr/'], auto_approve: true, digest: true };
    for (const run of autopilotRuns) {
      if (!run.stopped_at && Date.parse(run.ends_at) <= Date.now()) Object.assign(run, { stopped_at: run.ends_at, stop_reason: run.stop_reason ?? 'ended' });
    }
    const runs = autopilotRuns.filter((r) => r.graph_id === graph).sort((a, b) => b.started_at.localeCompare(a.started_at));
    if (!rest && method === 'GET') {
      return [200, { settings, windows: windowsOf(settings.account), run: runs.find((r) => !r.stopped_at) ?? null, runs: runs.filter((r) => r.stopped_at) }];
    }
    if (rest === 'settings' && method === 'PUT') {
      const body = await readBody(req);
      const slots = Number(body.slots);
      if (!Number.isInteger(slots) || slots < 1 || slots > 20) throw [400, 'slots is 1 to 20'];
      const saved = {
        graph_id: graph,
        account: body.account ?? null,
        slots,
        model: body.model ?? null,
        grants: body.grants ?? [],
        excluded_paths: body.excluded_paths ?? ['docs/adr/'],
        auto_approve: body.auto_approve ?? true,
        digest: body.digest ?? true,
      };
      autopilotSettings.set(graph, saved);
      return [200, saved];
    }
    if (rest === 'needs' && item && method === 'GET') return [200, { items: needs(graph, item).map(view) }];
    if (rest === 'runs' && method === 'POST') {
      const { ends_at, target = null, groom = false } = await readBody(req);
      if (!settings.account) throw [400, 'choose the account autopilot runs on first'];
      if (!ends_at === !target) throw [400, "give either ends_at or target: a run aimed at an item goes until it's done"];
      if (groom && !target) throw [400, 'only a run aimed at an item grooms what it needs'];
      if (target && needs(graph, target).length === 0) throw [400, "a run can only aim at an item of this graph that isn't done or dropped"];
      if (!target && !(Date.parse(ends_at) > Date.now() + 21 * 60_000)) throw [400, 'the end has to be more than 20 minutes away'];
      if (runs.some((r) => !r.stopped_at)) throw [409, 'a run is going on this graph already; stop it first'];
      const groomer = groom && needs(graph, target).some((i) => i.state === 'open' && !i.unattended) ? randomUUID() : null;
      const run = {
        id: randomUUID(),
        graph_id: graph,
        account: settings.account,
        started_at: now(),
        ends_at: new Date(target ? Date.now() + 7 * 24 * 3600_000 : ends_at).toISOString(),
        target,
        groomer,
        grooming: groomer !== null,
        stopped_at: null,
        stop_reason: null,
        released: false,
        stop_requested_at: null,
        sessions: [],
        auto_approve: settings.auto_approve ?? true,
        pace: windowsOf(settings.account) ? { at: now(), rate: null, rate_by: null, others: null, target: null, need: null, last_window: false, waiting: null } : null,
        waiting_on: null,
        stuck_since: null,
        ends_stuck_at: null,
        ...NO_DIGEST,
      };
      autopilotRuns.push(run);
      return [201, run];
    }
  }

  function undo(event) {
    const changed = () => [409, 'it has changed since; undo the later changes first'];
    const item = items.get(event.item_id);
    const graph = event.graph_id;
    let kind = event.kind;
    let [before, after] = [event.after, event.before];
    const touched = [];
    let clearsMark = false;
    switch (event.kind) {
      case 'rename': {
        const g = workGraphs.find((x) => x.id === graph);
        if (g.name !== before.name) throw changed();
        g.name = after.name;
        break;
      }
      case 'create':
        if (item.state === 'dropped') throw [409, 'the item is dropped already'];
        kind = 'state';
        before = { state: item.state };
        after = { state: 'dropped' };
        setState(item.id, 'dropped', false);
        touched.push(item.id);
        break;
      case 'edit':
        if (!same({ title: item.title, description: item.description }, before)) throw changed();
        clearsMark = item.description !== after.description;
        Object.assign(item, after);
        break;
      case 'unattended':
        if (item.unattended !== before.unattended) throw changed();
        item.unattended = after.unattended;
        break;
      case 'state':
        if (item.state !== before.state) throw changed();
        setState(item.id, after.state, false);
        touched.push(item.id);
        break;
      case 'move':
        if (item.parent_id !== before.parent_id || item.rank !== before.rank) throw changed();
        touched.push(item.id, ...(item.parent_id ? [item.parent_id] : []));
        Object.assign(item, after);
        break;
      case 'block': {
        const edge = edges.find(([b, x]) => b === before.blocker && x === before.blocked);
        if (!edge || (edge[2] ?? null) !== (before.delay ?? null)) throw changed();
        if (after) edge[2] = after.delay ?? null;
        else {
          edges = edges.filter((e) => e !== edge);
          kind = 'unblock';
        }
        break;
      }
      case 'until':
        if ((item.blocked_until ?? null) !== (before.blocked_until ?? null)) throw changed();
        item.blocked_until = after.blocked_until ?? null;
        break;
      case 'unblock':
        if (edges.some(([b, x]) => b === after.blocker && x === after.blocked)) throw changed();
        if (deadlocked([...edges, [after.blocker, after.blocked]])) throw [409, 'that would close a cycle'];
        edges.push([after.blocker, after.blocked, after.delay ?? null]);
        kind = 'block';
        break;
      case 'link':
        if (!same(links.get(before.id), before)) throw changed();
        links.delete(before.id);
        kind = 'unlink';
        touched.push(event.item_id);
        break;
      case 'unlink':
        if (links.has(after.id)) throw [409, `the item already links ${after.kind} ${after.target} again`];
        links.set(after.id, { ...after });
        kind = 'link';
        touched.push(event.item_id);
        break;
      case 'link_status': {
        const link = links.get(before.link);
        if (!link || link.status !== before.status) throw changed();
        link.status = after.status;
        touched.push(event.item_id);
        break;
      }
      default:
        throw [409, `a ${event.kind} change can't be undone`];
    }
    const inverse = record(graph, event.item_id, actor, kind, before, after, event.id);
    if (clearsMark) setMark(graph, event.item_id, actor, false);
    settleFrom(graph, actor, touched);
    return inverse;
  }
}

/** A graph's items, oldest first, for the mock agent's plan proposals. */
/** Sets what a graph's items cost: `docs/api.md`'s `WorkCosts`, given in part. */
export function setCosts(graph, costs) {
  graphCosts.set(graph, { available: true, costed: 0, enough: false, least: 10, spread: null, account: null, window_per_dollar: null, items: {}, ...costs });
  return graphCosts.get(graph);
}

export const itemsOf = (graph) => graphItems(graph).map(view);

/** One of the user's items, as the API shows it, or undefined. */
export const workItem = (id) => (items.has(id) ? view(items.get(id)) : undefined);

/** Links a session started for an item to it, which claims it (`api::create_session`). */
export function linkNewSession(id, session, actor) {
  const graph = items.get(id).graph_id;
  const link = { id: randomUUID(), item_id: id, kind: 'session', target: session, role: 'completes', status: 'open', created_at: now() };
  links.set(link.id, link);
  record(graph, id, actor, 'link', null, link);
  clearWrapUp(graph, id, actor);
  settleFrom(graph, actor, [id]);
}

/** A session hands its item back unfinished (`update_work`'s `wrap_up`, ADR 32): its link goes, its note stays. */
export function wrapUp(id, { session, note, repo = 'bo0tzz/sloppod', branch = null, run = null }) {
  const item = items.get(id);
  const link = itemLinks(id).find((l) => l.kind === 'session' && l.target === session);
  if (!item || !link) throw [409, "this session isn't linked to that item"];
  links.delete(link.id);
  const wrapped = { note, session_id: session, repo, branch: branch ?? `sloppod/${session.replaceAll('-', '').slice(0, 8)}`, run_id: run, at: now() };
  record(item.graph_id, id, 'dev', 'wrap_up', { wrapped_up: item.wrapped_up, link }, { wrapped_up: wrapped, link: null });
  item.wrapped_up = wrapped;
  settleFrom(item.graph_id, 'dev', [id]);
  return view(item);
}

/** The groomers of the runs going leave off, as finishing or parking them does. */
export function groomersDone() {
  for (const run of autopilotRuns) if (!run.stopped_at) run.grooming = false;
}

/**
 * A pass of the run going on `graph` finds nothing it may start, as the runtime's does: it records what it waits on,
 * and an aimed one is stuck from now unless it was already. With `end`, it has been stuck long enough and ends.
 */
export function autopilotNothingReady(graph, { end = false } = {}) {
  const run = autopilotRuns.find((r) => r.graph_id === graph && !r.stopped_at);
  if (!run) throw [404, 'no run is going on that graph'];
  const needed = run.target ? needs(graph, run.target) : [];
  run.waiting_on = needed.flatMap((item) => {
    const wait = (on, session_id = null) => [{ item_id: item.id, title: item.title, on, session_id }];
    if (item.state === 'active') return wait('session', itemLinks(item.id).find((l) => l.kind === 'session' && l.status === 'open')?.target ?? null);
    if (item.state !== 'open' || needed.some((part) => part.parent_id === item.id)) return [];
    return item.unattended ? [] : wait('owner');
  });
  run.stuck_since = run.target ? (run.stuck_since ?? now()) : null;
  run.ends_stuck_at = run.stuck_since ? new Date(Date.parse(run.stuck_since) + 12 * 3600_000).toISOString() : null;
  if (run.pace) run.pace = { ...run.pace, waiting: 'nothing it may start is ready' };
  if (end) Object.assign(run, { stopped_at: now(), stop_reason: 'stuck', pace: null, ends_stuck_at: null });
  return run;
}

/** Whether a run is going on an account (ADR 32). */
export const autopilotGoing = (account) => autopilotRuns.some((r) => r.account === account && !r.stopped_at && Date.parse(r.ends_at) > Date.now());

/** The item a session is for, as the runtime names it on the session: one an open link of it completes, still open or active. */
export function sessionWorkItem(session) {
  const link = [...links.values()].find(
    (l) => l.kind === 'session' && l.target === session && l.role === 'completes' && l.status === 'open' && ['open', 'active'].includes(items.get(l.item_id)?.state),
  );
  if (!link) return undefined;
  // How many of its parts are done, dropped ones aside, as the runtime counts them (ADR 35).
  const parts = children(link.item_id).filter((part) => part.state !== 'dropped');
  return {
    id: link.item_id,
    title: items.get(link.item_id).title,
    ...(parts.length ? { parts: { done: parts.filter((part) => part.state === 'done').length, total: parts.length } } : {}),
  };
}

/**
 * What the runtime's passes made of the run going on `graph`, set as a test needs it: `sessions` it started or woke (the
 * fields a session row has, each with its defaults) and `pace`, merged over what it has.
 */
export function autopilotSet(graph, { sessions, pace }) {
  const run = autopilotRuns.find((r) => r.graph_id === graph && !r.stopped_at);
  if (!run) throw [404, 'no run is going on that graph'];
  if (sessions) {
    run.sessions = sessions.map((s) => ({
      title: 'A session',
      phase: 'idle',
      deleted: false,
      item_id: null,
      woken: false,
      added_at: now(),
      current: true,
      told_to_wrap_up_at: null,
      wrapped_up_at: null,
      slot_seconds: 0,
      ...s,
      item_title: s.item_title ?? (s.item_id ? (items.get(s.item_id)?.title ?? null) : null),
    }));
  }
  if (pace && run.pace) run.pace = { ...run.pace, ...pace };
  return run;
}

/**
 * The dashboard's work items (#137): those handed back unfinished since `since` and still open, and those done since;
 * with `scope`, those of a run's sessions and items.
 */
export function dashboardItems(since, scope) {
  const after = (at) => at && Date.parse(at) > Date.parse(since);
  const graphName = (id) => workGraphs.find((g) => g.id === id)?.name ?? '';
  const all = [...items.values()];
  return {
    unfinished: all
      .filter((item) => item.wrapped_up && (item.state === 'open' || item.state === 'active') && after(item.wrapped_up.at))
      .filter((item) => !scope || scope.sessions.includes(item.wrapped_up.session_id))
      .sort((a, b) => b.wrapped_up.at.localeCompare(a.wrapped_up.at))
      .map((item) => ({
        id: item.id,
        graph_id: item.graph_id,
        graph: graphName(item.graph_id),
        title: item.title,
        note: item.wrapped_up.note,
        session_id: item.wrapped_up.session_id,
        repo: item.wrapped_up.repo ?? undefined,
        branch: item.wrapped_up.branch ?? undefined,
        at: item.wrapped_up.at,
      })),
    done_items: all
      .filter((item) => item.state === 'done' && after(item.settled_at) && (!scope || scope.items.includes(item.id)))
      .sort((a, b) => b.settled_at.localeCompare(a.settled_at))
      .map((item) => ({ id: item.id, graph_id: item.graph_id, graph: graphName(item.graph_id), title: item.title, at: item.settled_at })),
  };
}

/**
 * A run that has stopped, as a test needs it (#137): `{graph, account, started_at, stopped_at, stop_reason?, sessions?,
 * quota_at_start?, quota_at_stop?, digest_session?, digest?, digest_at?, digest_error?}`, its `sessions` as `autopilotSet`
 * takes them.
 */
export function autopilotPast({ graph, account, sessions = [], ...fields }) {
  const run = {
    id: randomUUID(),
    graph_id: graph,
    account,
    ends_at: fields.stopped_at,
    target: null,
    groomer: null,
    grooming: false,
    stop_reason: 'ended',
    released: false,
    stop_requested_at: null,
    waiting_on: null,
    stuck_since: null,
    ...NO_DIGEST,
    ...fields,
    sessions: sessions.map((s) => ({
      title: 'A session',
      phase: 'parked',
      deleted: false,
      item_id: null,
      woken: false,
      added_at: fields.started_at,
      current: true,
      told_to_wrap_up_at: null,
      wrapped_up_at: null,
      slot_seconds: 0,
      ...s,
      item_title: s.item_title ?? (s.item_id ? (items.get(s.item_id)?.title ?? null) : null),
    })),
  };
  autopilotRuns.push(run);
  return run;
}

/** A run by its id, with its graph's name and whether its settings have the digest on. */
export function autopilotRun(id) {
  const run = autopilotRuns.find((r) => r.id === id);
  if (!run) return undefined;
  return { run, digestOn: autopilotSettings.get(run.graph_id)?.digest ?? true, graph: workGraphs.find((g) => g.id === run.graph_id)?.name ?? '' };
}

/** The runs that stopped since `since`, newest first, for the dashboard. */
export const autopilotStopped = (since) =>
  autopilotRuns
    .filter((r) => r.stopped_at && Date.parse(r.stopped_at) > Date.parse(since))
    .sort((a, b) => b.stopped_at.localeCompare(a.stopped_at))
    .map((r) => ({
      id: r.id,
      graph_id: r.graph_id,
      graph: workGraphs.find((g) => g.id === r.graph_id)?.name ?? '',
      started_at: r.started_at,
      stopped_at: r.stopped_at,
      stop_reason: r.stop_reason,
      digest: Boolean(r.digest),
    }));

/** The sweep (#611) filing open issues no item links into a graph's Inbox, made when first needed: one item per title. */
export function sweepIntoInbox(graphId, titles) {
  const graph = workGraphs.find((g) => g.id === graphId);
  if (!graph) throw [404, 'no such graph'];
  const add = (title, parent, description = '') => {
    const item = {
      id: randomUUID(),
      graph_id: graphId,
      parent_id: parent,
      title,
      description,
      state: 'open',
      rank: place(graphId, parent, null, undefined),
      unattended: false,
      wrapped_up: null,
      blocked_until: null,
      settled_at: null,
      by_rules: false,
      created_at: now(),
      updated_at: now(),
    };
    items.set(item.id, item);
    record(graphId, item.id, 'sloppod', 'create', null, { title, description, parent_id: parent, rank: item.rank });
    return item.id;
  };
  if (!graph.inbox_id || items.get(graph.inbox_id)?.state === 'dropped' || !items.has(graph.inbox_id)) {
    graph.inbox_id = add('Inbox', null, "Open issues no item linked, which sloppod's sweep files here (#611).");
  }
  const filed = titles.map((title) => add(title, graph.inbox_id));
  settleFrom(graphId, 'sloppod', filed);
  return graph;
}

/** A graph as the list of graphs gives it, with its Inbox and how many of its parts wait, once it has one. */
export function listedGraph(graph) {
  const { inbox_id, ...rest } = graph;
  const inbox = inbox_id ? items.get(inbox_id) : undefined;
  if (!inbox || inbox.state === 'dropped') return rest;
  const waiting = children(inbox.id).filter((item) => item.state === 'open' || item.state === 'active').length;
  return { ...rest, inbox_id, inbox_waiting: waiting };
}

/** The grants a graph's autopilot settings start its sessions with. */
export const autopilotGrants = (graph) => autopilotSettings.get(graph)?.grants ?? [];
