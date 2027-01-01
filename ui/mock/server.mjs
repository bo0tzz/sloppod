#!/usr/bin/env node
// A mock sloppod runtime implementing docs/api.md (REST and ACP over /acp) with a scripted fake agent.
//
//   node mock/server.mjs [--port 8080] [--static build] [--delay 40] [--no-seed]
//
// --static serves a built UI with SPA fallback, like the runtime does. --delay is the pause between
// streamed chunks in milliseconds; turn steps are multiples of it. A new session's agent takes eight
// steps to start, or three seconds when its first message contains "slow start" (for testing the queue).

import { createHash, randomBytes, randomUUID } from 'node:crypto';
import fs from 'node:fs';
import http from 'node:http';
import path from 'node:path';
import { parseArgs } from 'node:util';
import { formatPatch, structuredPatch } from 'diff';
import { WebSocketServer } from 'ws';
import { forgeHost, issueUrl, pullUrl, repoUrl } from '../src/lib/forge.ts';
import { handleBoards, setBoardPosts } from './boards.mjs';
import { mintPreview, startPreviewHost } from './previews.mjs';
import { handleSkills, proposedSkill, proposedSkillDetail, saveProposedSkill } from './skills.mjs';
import { createTagOnSession, handleSessionTags, handleTags, tagSessionRepo } from './tags.mjs';
import { handlePresets } from './presets.mjs';
import { autopilotGoing, autopilotGrants, autopilotNothingReady, autopilotPast, autopilotRun, autopilotSet, autopilotStopped, dashboardItems, groomersDone, handleWork, itemsOf, linkNewSession, setCosts, sweepIntoInbox, workGraphs, sessionWorkItem, workItem, wrapUp } from './work.mjs';

const { values: args } = parseArgs({
  options: {
    port: { type: 'string', default: process.env.PORT ?? '8080' },
    static: { type: 'string' },
    delay: { type: 'string', default: process.env.MOCK_DELAY ?? '40' },
    'no-seed': { type: 'boolean', default: false },
  },
});

const DELAY = Number(args.delay);
/** How many updates a UI gets at once, as the runtime sends them. */
const HISTORY_PAGE = 2000;
/** The page loads and history reads use: `/_mock/history-page?size=` makes it smaller, so a test can outgrow it with a
 * run of messages the browser renders quickly. */
let historyPage = HISTORY_PAGE;
/**
 * One sequence for every session, as the runtime's is (`session_events.seq`): a session's own numbers then have gaps
 * where other sessions wrote in between, which is what a UI catching one up has to work with (#93).
 */
let eventSeq = 0;
const REPOS = ['bo0tzz/sloppod', 'bo0tzz/memini', 'immich-app/static-pages'];
// The adapter's model picker, as it appears in `configOptions`.
const MODELS = [
  { value: 'default', name: 'Default (recommended)', description: 'Sonnet' },
  { value: 'sonnet', name: 'Sonnet' },
  { value: 'opus', name: 'Opus' },
  { value: 'haiku', name: 'Haiku' },
];
/** The user's defaults for new sessions. `models` fills in once a session has offered them. */
const settings = { model: null, sub_session_model: null, models: [], review: 'off', timezone: null, instructions: null, session_budget: null, autopilot_suggest_hours: 24 };
const CANCELLED = Symbol('cancelled');
const LINK_DROPPED = Symbol('link dropped');

/** @type {Map<string, MockSession>} */
const sessions = new Map();
const proposals = new Map();
/** What agents highlighted for the user (#439), by id. */
const highlights = new Map();
/** The files agents showed (ADR 34), and their bytes. */
const shownFiles = new Map();
const shownBytes = new Map();
// The shown files the agent deleted from its workspace since: the files host serves their copies, and says so in `gone`.
const shownDeleted = new Set();
/** The ports sessions showed (`show_user {port}`, ADR 34), by id. */
const shownPorts = new Map();
// Shown files published at public links (ADR 34, 2026-12-21), by id, and the snapshots' bytes, by snapshot id.
const publications = new Map();
const snapshots = new Map();

/** Freezes a shown file as a snapshot, as the runtime does when publishing is proposed or done. */
function freezeShown(file) {
  const id = randomUUID();
  snapshots.set(id, { bytes: shownBytes.get(file.id), type: file.content_type, name: file.name });
  return id;
}

/** Publishes a snapshot of a shown file: at its live link, or a new one. */
function publishSnapshot(file, snapshot, expiresAt, keep, views) {
  // A link past its expiry ends here, as the runtime ends it: publishing again makes a new link.
  for (const p of publications.values()) {
    if (p.shown_id === file.id && !p.revoked_at && p.expires_at && Date.parse(p.expires_at) <= Date.now()) p.revoked_at = p.expires_at;
  }
  const live = [...publications.values()].find((p) => p.shown_id === file.id && !p.revoked_at && !p.handler);
  // Kept, only at that link while it's live, with the expiry it has: none when it ended.
  if (keep) return live?.id === keep ? Object.assign(live, { snapshot, updated_at: now() }, views ? { views_left: views } : {}) : null;
  // Again, it keeps the link's expiry unless one is given, as the runtime does.
  if (live) {
    return Object.assign(live, { snapshot, updated_at: now() }, expiresAt ? { expires_at: expiresAt } : {}, views ? { views_left: views } : {});
  }
  const id = randomUUID();
  const publication = {
    id,
    session_id: file.session_id,
    shown_id: file.id,
    name: file.name,
    url: `/public/${randomUUID().replaceAll('-', '')}/${encodeURIComponent(file.name)}`,
    content_type: file.content_type,
    size: file.size,
    created_at: now(),
    updated_at: now(),
    ...(expiresAt ? { expires_at: expiresAt } : {}),
    ...(views ? { views_left: views } : {}),
    snapshot,
  };
  publications.set(id, publication);
  return publication;
}

/** The "Open in …" handlers (ADR 34, 2026-12-23): the runtime's, then the owner's, added in Settings. */
const BUILTIN_HANDLERS = [
  {
    id: 'orcaslicer',
    name: 'OrcaSlicer',
    accepts: ['3mf', 'stl', 'step', 'stp', 'obj'],
    template: 'orcaslicer://open?file={url}',
    hint: 'Needs OrcaSlicer installed, with a download folder set in its preferences.',
    views: 1,
    builtin: true,
  },
];
const ownerHandlers = [];

/** Publishes a shown file to open in a handler's app: always at a new link, apart from the file's own. */
function openShown(file, handler) {
  const id = randomUUID();
  const publication = {
    id,
    session_id: file.session_id,
    shown_id: file.id,
    name: file.name,
    url: `/public/${randomUUID().replaceAll('-', '')}/${encodeURIComponent(file.name)}`,
    content_type: file.content_type,
    size: file.size,
    created_at: now(),
    updated_at: now(),
    expires_at: new Date(Date.now() + 10 * 60_000).toISOString(),
    views_left: handler.views,
    handler: handler.name,
    snapshot: freezeShown(file),
  };
  publications.set(id, publication);
  return publication;
}

const publicPublication = ({ snapshot: _snapshot, ...publication }) => publication;
const withPublication = (shown) => {
  const live = [...publications.values()].find((p) => p.shown_id === shown.id && !p.revoked_at && !p.handler);
  return live ? { ...shown, publication: publicPublication(live) } : shown;
};
/** Set by `/_mock/previews?off=1`: the deployment has no preview domain, so ports and the pane don't open. */
let previewsOff = false;
/** Sessions' waits (`wait_for`, #72) by id; `/_mock/wait` sets one, as the agent would. */
const waits = new Map();
/** Secrets agents asked for with `request_secret` (ADR 36), by id. */
const secretRequests = new Map();
/**
 * The age recipient the mock's `.sops.yaml` names: post-quantum, as `age-keygen` makes them now. Its identity is the
 * tests' (`tests/e2e.spec.ts`), to open what the browser sealed.
 */
const SOPS_RECIPIENT =
  'age1pq1e4vt5dkmgw2dxqcddfdnvrquqpqt208uw3ft2l2hzkjz56mvjrrspzakx25fxtlj4xstnhyxanvspwsjn28ez6a3kkm3535sr3cg9dznrkqtetrgeyyc5c78jdt9pxep8d4fyasdpqaal8q8ataq4gxqh9ua8vw2xftd4ay42yaf5y4nq9a59wkpgfw9g2y090j4gursr7uqzte3mwf309zk7yyvzu52vdj9x2nwvap74jnlxweg2dehfgdvy0y3yjjxf7jke062vzrp4rnx0rvwtdcgvyr848v2vrwpwnwt3vefkw6xe7txnunvrpafc2f903teu9fs9947wjtze2wp2xvk5thyq7qr8dztkd9vck9xh0fk4p5j7f0mppgtr92ehm2yw3xeyq4fefp9gq3lu7p293y4pzgm8r26x2y57yucpjgcdf6ppv0zvlev5ylhdw3jf49zyhvyc384rtl8tqmq60qjrqtzs2jsrre2w90mkppvex5dldjt689qplk5qvqny8y4cpex20mgaz2ve2nt33l5qnxusxp9p45su79p5pyeyvtcc9d0sgqs5zyxy6cy458jp3vyuveru5rg50dh2znrxecnff82sjqdg6qljhs3uc293tzjsudqntpzg7tstww80uk80fcszwkj8zw06dkxxl43zea4jfseq5uhavd2uenxq9auxhvxhee5hdtayygup5jkrx5243t62zufjs9mgccl55t8uh65kmpcgk7h5gdj72nhufrcuay4y6s6xg4trj9hscjhjjjw79t8u87thmczdpfxnf7h059rjw6gpgu8vkp48z78ycvwf95ef5u2ghnggvwkg5m9pjh8x7t95gekgmxnhgjm5c0832tlppq3j3mkpmcgcg7p88hmpfhw8hy6fvwvzdsyx7fpxaufrd9xz0pedkmh64g229qp4gu655udgugh4s2pgkh9ntzg98fwfvxymdyanxsyunq4dzmekavva3d8vhqqsm9rxzg5hkwlhqqnyefxhqgx06u34rg5kq7wcmg5ugm3jsu9a3zcjnnuh47pt2pukkjazqeyp85zwuwe9x9jfqjcwtqej27gnasqwwsukz75eg0uz5mrg6tjvszs6elmtttewhtmx5qlvdsdt9zn37hr0aq7hnj3k9fy04wrmadv2pdzptrxexsqpgdhu44ltku3f6ahckjyxzdr8n9j735xvlpcjegtp8njpy3hryh967cjl0qu2et5t2kxcwgan2p7pnz6evr8wwctwu8m4fz8exq6cpsyz5u3z46mtlsm2recm9pmn9t0tk590rz95jnyc3zpupz8ly2sygfqpv52jfmhrjtq6p2useaxa4fnvsns0kefz50wzzt4p5jejsa2rq3fhrhf25vfh9ahq7u7235jkevs54jdcxjnwwns9cj9w9ztfg5ycg9fch284y59cq7qqg2ncd9k0e27j64dx6zewlrtl7xppy94xqvr4njncwekaaaau0v6pvus4023y43ljwprhd3a58qhvm4m2gxlsarxfj4z6qs5nm2cf2n50c68qgjjmdfj5ggjyxyev4knrh0tgm2w27hs02my3tujdm0t8elpqp9ncp2uzlq6scqukzf8gkn2cf8vtju0wpkff73fdrtrhmu0n32e6j53a2cpwut4q6r60pcyhvvrjnyjxx2xqc2nluk5ft9488nskyh2a3chqpskdk3j2nvcnpmqgxlazqrt5r3hphz62pdjw7tysyhyujaawep6ptep8nfrcfhfpy0f89n93rncjzkkz9twq9rqgsdm9r9t8r7tnr2mdkcfgfggfj2jw0pum6kf0lszhlagfqkg6y22w7xdmf2qte9uznc4aqd5jcvg7upn4rmkjk0v7ak8lhqavm99djz6her0t8axqf5z40qwxk2j37ndwyzmk8gy';
/** Review rounds by proposal id (ADR 24). */
const reviews = new Map();
/** The user's requests for changes by proposal id (#52), as `change_requests` keeps them. */
const changeRequests = new Map();
const connections = new Set();
const credentials = [];
/** The user's own capabilities, `{id, name, description, mcp_url, credential_id?, created_at, source?}`. */
const definitions = [];
/** What the definition sources offer (#405), as the ToolHive source would; `/_mock/offered` sets one's availability. */
const offered = [
  {
    reference: 'toolhive/MCPServer/observability/victoriatraces',
    name: 'victoriatraces',
    kind: 'MCPServer',
    object: 'observability/victoriatraces',
    url: 'http://mcp-victoriatraces-proxy.observability.svc.cluster.local:8080/mcp',
    available: true,
    headers: [],
  },
  {
    reference: 'toolhive/MCPServerEntry/toolhive/kubesearch',
    name: 'kubesearch',
    kind: 'MCPServerEntry',
    object: 'toolhive/kubesearch',
    url: 'https://kubesearch.example.com/mcp',
    available: true,
    headers: ['x-api-key'],
  },
  {
    reference: 'toolhive/MCPRemoteProxy/toolhive/notion',
    name: 'notion',
    kind: 'MCPRemoteProxy',
    object: 'toolhive/notion',
    url: '',
    available: false,
    headers: [],
  },
  {
    // Named like a built-in: it's added under a name of the user's choosing, never granted straight away.
    reference: 'toolhive/MCPServer/tools/github',
    name: 'github',
    kind: 'MCPServer',
    object: 'tools/github',
    url: 'http://mcp-github-proxy.tools.svc.cluster.local:8080/mcp',
    available: true,
    headers: [],
  },
];
/** Set by `/_mock/quotas`: what `GET /api/v1/quotas` answers. */
let quotas = [];
/** Set by `/_mock/reset-answers`: what using a reset answers, one per request (`{outcome, windows_reset}` or `{status, message}`). */
let resetAnswers = [];
/** The bodies of the requests to use a reset, since the answers were last set. */
let resetUses = [];
/** Set by `/_mock/suggestions`: what `GET /api/v1/autopilot/suggestions` answers, less the runs suggested on an account a run is going on. */
let suggested = { suggestions: [], recheck_at: null };

const now = () => new Date().toISOString();
const sleep = (ms) => new Promise((resolve) => setTimeout(resolve, ms));
const sha = () => randomBytes(20).toString('hex');

/**
 * What the agent did last after `update`, as the runtime keeps it on the session (`doing`): its latest tool call's
 * title, or the first 200 characters of its latest message; undefined when the update changes nothing.
 */
function nextDoing(was, update, at) {
  const title = (update.title ?? '').trim();
  if (update.sessionUpdate === 'user_message_chunk' || update.sessionUpdate === 'agent_thought_chunk') {
    if (was) was.ended = true;
    return undefined;
  }
  if (update.sessionUpdate === 'tool_call' && title) return { kind: 'tool', text: title, at, tool: update.toolCallId };
  if (update.sessionUpdate === 'tool_call_update' && title && was?.tool && was.tool === update.toolCallId && was.text !== title) {
    return { ...was, text: title, at };
  }
  if (update.sessionUpdate !== 'agent_message_chunk') return undefined;
  const chunk = update.content?.text ?? '';
  if (was?.kind === 'message' && !was.ended && was.message === update.messageId) {
    if (was.text.length >= 200 || !chunk) return undefined;
    return { ...was, text: (was.text + chunk).slice(0, 200), at };
  }
  if (!chunk.trim()) return undefined;
  return { kind: 'message', text: chunk.trimStart().slice(0, 200), at, message: update.messageId };
}

class MockSession {
  constructor(data) {
    this.data = data;
    data.tags ??= [];
    // What waits on the user, as the runtime counts it on the session (#368); read when the session is sent.
    Object.defineProperty(data, 'waiting', {
      enumerable: true,
      get: () => {
        const pending = [...this.pending.values()];
        return {
          proposals: [...proposals.values()].filter((p) => p.session_id === data.id && p.status === 'pending').length,
          questions: pending.filter((p) => p.method === 'elicitation/create').length,
          permissions: pending.filter((p) => p.method !== 'elicitation/create').length,
          highlights: [...highlights.values()].filter((h) => h.session_id === data.id && !h.seen_at && !h.retracted_at && !isSnoozed(h)).length,
          secrets: [...secretRequests.values()].filter((r) => r.session_id === data.id && r.state === 'open').length,
        };
      },
    });
    // Like `waiting`, kept live by the runtime and read when the session is sent.
    Object.defineProperty(data, 'queued', { enumerable: true, get: () => (this.waiting ?? []).length });
    Object.defineProperty(data, 'work_item', { enumerable: true, get: () => sessionWorkItem(data.id) });
    Object.defineProperty(data, 'waits', { enumerable: true, get: () => [...waits.values()].filter((w) => w.session_id === data.id).length });
    data.condition_wakes ??= 0;
    /** Every `session/update` params object, replayed by `session/load`. */
    this.log = [];
    /** @type {Set<Connection>} */
    this.subscribers = new Set();
    /** Open permission requests by toolCallId. */
    this.pending = new Map();
    this.turn = null;
    /** Set by an "always allow" answer: later edits in this session don't ask. */
    this.alwaysAllow = false;
    this.model = settings.model ?? 'default';
    /** Prompts sent before the agent was up: {text, done(stopReason), fail(error)}. */
    this.queue = [];
    this.startTimer = null;
  }

  emit(update, at = now()) {
    // Like the runtime, an update says where it falls in the log — one sequence for every session, from 1, which is
    // what a read position counts in — and when it was recorded.
    const params = { sessionId: this.data.id, update, _meta: { sloppod: { seq: ++eventSeq, at } } };
    this.log.push(params);
    this.data.active_at = now();
    for (const conn of this.subscribers) conn.notify('session/update', params);
    // Like the runtime, the seq of its last agent message, which a list goes by for what's unread: pushed a moment
    // after, once for a run of chunks, not with every one.
    if (update.sessionUpdate === 'agent_message_chunk') {
      this.data.reply_seq = params._meta.sloppod.seq;
      this.replyPush ??= setTimeout(() => {
        this.replyPush = undefined;
        this.push();
      }, 250);
    }
    const doing = nextDoing(this.data.doing, update, at);
    if (doing) {
      this.data.doing = doing;
      this.push();
    }
    // Like the runtime, it keeps how far along the agent's latest plan is with the session (ADR 35).
    if (update.sessionUpdate === 'plan') {
      const entries = update.entries ?? [];
      const current = entries.find((entry) => entry.status === 'in_progress')?.content;
      this.data.plan = entries.length
        ? { done: entries.filter((entry) => entry.status === 'completed').length, total: entries.length, ...(current ? { current } : {}) }
        : undefined;
      this.push();
    }
    // Like the runtime, it keeps how full the context is with the session (#508).
    if (update.sessionUpdate === 'usage_update' && typeof update.used === 'number' && typeof update.size === 'number') {
      this.data.context = { used: update.used, size: update.size };
      this.push();
    }
  }

  setPhase(phase) {
    // The agent's declaration that it's done stands until something reaches it, which starts a turn, or it's woken.
    if (phase === 'working' || (this.data.phase === 'parked' && phase !== 'parked')) delete this.data.finished;
    this.data.phase = phase;
    // As in the runtime: settling (#509) holds only while it's parked.
    // And being archived (ADR 25): waking resumes it.
    if (phase !== 'parked') {
      delete this.data.settled_at;
      delete this.data.archived_at;
    }
    this.broadcast();
  }

  broadcast() {
    this.data.updated_at = now();
    this.push();
  }

  /** Sends the session as it is: what it waits on changing doesn't move `updated_at` in the runtime. */
  push() {
    // As the runtime pushes each change to the owner's connections, whichever session they show.
    for (const conn of connections) conn.notify('_sloppod/session', { session: this.data });
  }

  configOptions() {
    return [
      {
        id: 'model',
        name: 'Model',
        description: 'AI model to use',
        category: 'model',
        type: 'select',
        currentValue: this.model,
        // On an endpoint's model Claude Code still lists its aliases, each with the endpoint's model behind it.
        options: this.data.model?.startsWith('endpoint:')
          ? MODELS.map(({ value }) => ({ value, name: `${this.data.model.split(':').slice(2).join(':')} (${value})` }))
          : MODELS,
      },
    ];
  }
}

class Connection {
  constructor(ws) {
    this.ws = ws;
    this.loaded = new Set();
    this.nextId = 1;
    this.awaiting = new Map();
  }

  send(message) {
    if (this.ws.readyState === this.ws.OPEN) this.ws.send(JSON.stringify(message));
  }

  notify(method, params) {
    this.send({ jsonrpc: '2.0', method, params });
  }

  request(method, params, onResponse) {
    const id = this.nextId++;
    this.awaiting.set(id, onResponse);
    this.send({ jsonrpc: '2.0', id, method, params });
    return id;
  }

  respond(id, result) {
    this.send({ jsonrpc: '2.0', id, result });
  }

  error(id, code, message) {
    this.send({ jsonrpc: '2.0', id, error: { code, message } });
  }
}

// --- the fake agent -------------------------------------------------------------------------

const FILE = 'ui/src/lib/acp/connection.ts';
const OLD_SNIPPET = `  #scheduleReconnect() {
    this.#timer = setTimeout(() => this.connect(), 1000);
  }`;
const NEW_SNIPPET = `  #scheduleReconnect() {
    const delay = Math.min(500 * 2 ** this.#attempt, MAX_BACKOFF_MS);
    this.#attempt++;
    this.#timer = setTimeout(() => this.connect(), delay);
  }`;
const TEST_OUTPUT = `> sloppod-ui@0.0.0 test
> playwright test reconnect

Running 3 tests using 1 worker

  ✓  1 reconnect.spec.ts:5:1 › reconnects after the socket drops (1.2s)
  ✓  2 reconnect.spec.ts:18:1 › backs off between attempts (2.4s)
  ✓  3 reconnect.spec.ts:31:1 › replays history once after reconnecting (1.1s)

  3 passed (5.3s)`;

const QUESTIONS = [
  {
    question: 'Which backoff strategy should reconnects use?',
    header: 'Backoff',
    multiSelect: false,
    options: [
      {
        label: 'Exponential',
        description: 'Double the delay after each failure, capped at 10 s',
        preview: 'delay = Math.min(500 * 2 ** attempt, 10_000);',
      },
      { label: 'Fixed', description: 'Retry every second' },
      { label: 'Jittered' },
    ],
  },
  {
    question: 'Which tests should I add?',
    header: 'Tests',
    multiSelect: true,
    options: [{ label: 'Unit' }, { label: 'End-to-end', description: 'Playwright against the mock runtime' }],
  },
];

/** AskUserQuestion as an ACP form elicitation, built the way claude-agent-acp builds it. */
function questionsToElicitation(questions, sessionId, toolCallId) {
  const single = questions.length === 1;
  const properties = {};
  questions.forEach((question, index) => {
    const options = question.options.map((option) => ({
      const: option.label,
      title: option.label,
      ...(option.description ? { description: option.description } : {}),
      ...(option.preview ? { _meta: { '_claude/askUserQuestionOption': { preview: option.preview } } } : {}),
    }));
    const title = question.header || undefined;
    const description = single ? undefined : question.question;
    properties[`question_${index}`] = question.multiSelect
      ? { type: 'array', title, description, items: { anyOf: options } }
      : { type: 'string', title, description, oneOf: options };
    properties[`question_${index}_custom`] = {
      type: 'string',
      title: 'Other',
      description: question.multiSelect
        ? 'Type your own answer to add to your selection above (optional).'
        : 'Type your own answer, or add a note to the option you chose above (optional).',
    };
  });
  return {
    mode: 'form',
    sessionId,
    toolCallId,
    message: single ? questions[0].question : 'Please answer the following questions.',
    requestedSchema: { type: 'object', properties },
  };
}

function summariseAnswers(questions, content) {
  return questions.flatMap((question, index) => {
    const value = content[`question_${index}`];
    const picks = Array.isArray(value) ? value : value ? [value] : [];
    const custom = typeof content[`question_${index}_custom`] === 'string' ? content[`question_${index}_custom`].trim() : '';
    const answer = question.multiSelect || !picks.length ? [...picks, ...(custom ? [custom] : [])].join(', ') : picks[0];
    const note = !question.multiSelect && picks.length && custom ? ` (note: ${custom})` : '';
    return answer ? [`${question.header}: ${answer}${note}.`] : [];
  });
}

function chunks(text) {
  const words = text.match(/\S+\s*/g) ?? [text];
  const out = [];
  for (let i = 0; i < words.length; i += 3) out.push(words.slice(i, i + 3).join(''));
  return out;
}

function promptText(prompt) {
  return (Array.isArray(prompt) ? prompt : [])
    .map((block) => (block?.type === 'text' ? block.text : ''))
    .join('');
}

function echoUser(
  session,
  text,
  { steering = false, notice = false, summary = null, messageId = randomUUID(), images = [], edits = null } = {},
) {
  const sloppod = {
    ...(steering ? { steering: true } : {}),
    ...(edits ? { edits } : {}),
    ...(notice ? { notice: true } : {}),
    ...(summary ? { summary } : {}),
  };
  session.emit({
    sessionUpdate: 'user_message_chunk',
    content: { type: 'text', text },
    messageId,
    ...(Object.keys(sloppod).length ? { _meta: { sloppod } } : {}),
  });
  for (const image of images) session.emit({ sessionUpdate: 'user_message_chunk', content: image, messageId });
}

/**
 * Tells the agent about something sloppod did, like deciding a proposal: recorded as a notice, steered
 * into a running turn, or answered with a short turn of its own when the agent is idle.
 */
async function notifyAgent(session, text, ack, echo = true) {
  if (session.turn) {
    // Shown when the turn takes it (`takeSteer`), not now: in the middle of a reply, it would split it (#420).
    session.turn.steers.push({ text, ack, notice: echo });
    return;
  }
  if (echo) echoUser(session, text, { notice: true });
  // Like the runtime, which queues a notice until the agent can take it rather than dropping it.
  if (session.data.phase !== 'idle') {
    if (sessions.has(session.data.id) && !['stopped', 'parked'].includes(session.data.phase)) {
      setTimeout(() => void notifyAgent(session, text, ack, false), DELAY * 4);
    }
    return;
  }
  const turn = { cancelled: false, steers: [{ text, ack }] };
  session.turn = turn;
  session.setPhase('working');
  try {
    await sleep(DELAY * 2);
    // This one, and any that arrive while it's answered.
    while (turn.steers.length > 0) {
      const messageId = randomUUID();
      for (const piece of chunks(takeSteer(session, turn))) {
        session.emit({ sessionUpdate: 'agent_message_chunk', content: { type: 'text', text: piece }, messageId });
        await sleep(DELAY);
      }
    }
  } finally {
    session.turn = null;
    if (sessions.has(session.data.id) && session.data.phase !== 'stopped') session.setPhase('idle');
    keepNotices(session, turn);
  }
}

const sessionBranch = (session) => `sloppod/${session.data.id.slice(0, 8)}`;
const hasRepoGrant = (session, repo) =>
  session.data.grants.some((grant) => grant.capability === 'repo' && grant.params.repo === repo);

/** What the runtime says of each capability that can be granted while a session runs (`grants::describe`). */
const grantable = {
  model: "Claude's API, with the first of the owner's Claude accounts this grant names.",
  github: "GitHub's API and git.",
  packages: 'Package registries and tool downloads.',
  'web:read': 'Any public website or API, read only: `GET` and `HEAD` without a body. Runs out a day after it was last used.',
  docs: 'Library documentation, through Context7.',
  codex: "Codex's API on chatgpt.com, with the first of the owner's ChatGPT logins this grant names.",
  subsessions: "Start sub-sessions of its own (`spawn_session`), each with its own pod and at most this session's grants.",
  history: "Search and read the user's other sessions' histories (`sessions_search`, `sessions_read`), on the repositories this session holds. Its own history it can always read.",
};


/** What the runtime says of a `host` grant (`capabilities::describe`). */
const hostDescription = (host) => `${host}, on ports 443 and 80, with any method and without credentials.`;

/** The hosts the user lets all their sessions reach directly (`owner_hosts`). */
const ownerHosts = [];
/** The deployment's package hosts, a few of them. */
const PACKAGE_HOSTS = ['crates.io', 'registry.npmjs.org', 'pypi.org'];


/** What the deployment offers of `kube` (`KubeAccess::offer`). */
const KUBE = {
  levels: [
    { name: 'read', cluster_role: 'sloppod-kube-read', writes: false },
    { name: 'write', cluster_role: 'sloppod-kube-write', writes: true },
    { name: 'admin', cluster_role: 'sloppod-kube-admin', unavailable: "its ClusterRole sloppod-kube-admin isn't there" },
  ],
  namespaces: ['app', 'sloppod'],
  cluster: true,
  max_write_hours: 8,
};
/** A `kube` grant checked as the runtime would (`KubeAccess::check`), or why it's refused. */
/** What the mock offers of `namespace` (ADR 13): the default quota and the most a grant may ask for. */
const NAMESPACE = {
  default: { cpu: '2', memory: '4Gi', storage: '10Gi', pods: '10' },
  max: { cpu: '8', memory: '16Gi', storage: '50Gi', pods: '50' },
};
const quantity = (text) => {
  const m = /^(\d+(?:\.\d+)?)(m|k|M|G|T|Ki|Mi|Gi|Ti)?$/.exec(String(text).trim());
  if (!m) return NaN;
  const scale = { m: 1e-3, k: 1e3, M: 1e6, G: 1e9, T: 1e12, Ki: 2 ** 10, Mi: 2 ** 20, Gi: 2 ** 30, Ti: 2 ** 40 }[m[2]] ?? 1;
  return Number(m[1]) * scale;
};
/** A `namespace` grant's quota, checked as the runtime does: the default for what it leaves out, within the max. */
function checkQuota(asked) {
  const quota = { ...NAMESPACE.default, ...(asked ?? {}) };
  for (const part of ['cpu', 'memory', 'storage', 'pods']) {
    const value = quantity(quota[part]);
    if (!(value > 0)) return { error: `\`quota.${part}\` is a Kubernetes quantity above none` };
    if (value > quantity(NAMESPACE.max[part])) return { error: `\`quota.${part}\` is at most ${NAMESPACE.max[part]} on this deployment` };
  }
  return { quota };
}
const namespaceDescription = (namespace, q) =>
  `A namespace of its own, ${namespace}, for workloads such as a throwaway database; at most ${q.cpu} CPU, ${q.memory} of memory, ${q.storage} of storage and ${q.pods} pods in all.`;

function checkKube(params) {

  const level = KUBE.levels.find((l) => l.name === params?.level && !l.unavailable);
  if (!level) return { error: '`level` is one of read, write' };
  const cluster = params.cluster === true;
  if (cluster && params.namespaces) return { error: 'give `namespaces` or `cluster: true`, not both' };
  const namespaces = cluster ? (level.writes ? KUBE.namespaces : []) : (params.namespaces ?? []);
  if (!cluster && namespaces.length === 0) return { error: 'name the `namespaces`, from app, sloppod, or ask for `cluster: true`' };
  const refused = namespaces.find((ns) => !KUBE.namespaces.includes(ns));
  if (refused) return { error: `the namespace ${refused} can't be granted; these can: ${KUBE.namespaces.join(', ')}` };
  const sensitive = cluster || namespaces.includes('sloppod');
  const warnings = level.writes && sensitive ? ["in sloppod: can read sloppod's database password and master key"] : [];
  const scope = cluster && !level.writes ? 'across the cluster' : `in ${namespaces.join(', ')}`;
  return {
    params: { level: level.name, cluster_role: level.cluster_role, writes: level.writes, warnings, sensitive, ...(cluster ? { cluster: true } : {}), ...(namespaces.length ? { namespaces } : {}) },
    description: `The Kubernetes API with the level ${level.name} (${level.cluster_role}) ${scope}, through kubectl.`,
    checked: JSON.stringify([level.cluster_role, namespaces, cluster]),
    writes: level.writes,
    sensitive,
    warnings,
  };
}
/** What the runtime says of a `work` grant (`grants::describe`). */
const workDescription = (graph, level) =>
  `The work graph ${graph.name} (${graph.id}): ${
    { plan: 'read it, track work in it, and propose plan changes (ranking, reparenting, dropping)', track: 'read it and track work in it: add items and edges, link work, move items between open, active and done', read: 'read it' }[level]
  }.`;

/** The kind of account a model grant names (`capabilities::account_kind`). */
const accountKinds = { model: 'claude', codex: 'chatgpt' };

function withAccount(capability, params) {
  const kind = accountKinds[capability];
  if (!kind || params.credentials) return params;
  const accounts = credentials.filter((c) => c.kind === kind).sort((a, b) => Number(b.default) - Number(a.default));
  return accounts.length ? { ...params, credentials: accounts.map((c) => c.id) } : params;
}

// A model grant names all the owner's accounts of its kind when it's made, the default first, and keeps them (ADR 29).
// `web:read` given without an expiry runs out a day after its last use (ADR 11), as `capabilities::idle_expiry` says.
const IDLE_FOR = { 'web:read': 86400 };
const newGrant = (capability, params, description, expires_at) => ({
  id: randomUUID(),
  capability,
  params: withAccount(capability, params),
  description,
  created_at: now(),
  ...(expires_at ? { expires_at } : {}),
  ...(!expires_at && IDLE_FOR[capability]
    ? { expires_at: new Date(Date.now() + IDLE_FOR[capability] * 1000).toISOString(), idle_for: IDLE_FOR[capability] }
    : {}),
});

/** The credentials a repository grant can name: GitHub tokens, and Forgejo ones (ADR 40). */
const isRepoToken = (credential) => credential.kind === 'github-user' || credential.kind === 'forgejo';

/** The repository as a token reaches it: as it lists it, or, for a token that reaches more than it lists, any well-formed
 * name on its own forge (which decides when it's used); undefined if it doesn't. */
function tokenReaches(token, wanted) {
  const listed = token.config.repositories.find((r) => r.toLowerCase() === String(wanted).toLowerCase());
  const { host } = token.config;
  const path = host ? String(wanted).slice(host.length + 1) : String(wanted);
  const wellFormed =
    (!host || String(wanted).toLowerCase().startsWith(`${host}/`)) && /^[A-Za-z0-9-]{1,39}\/[A-Za-z0-9._-]{1,100}$/.test(path) && !['.', '..'].includes(path.split('/')[1]);
  return listed ?? (token.config.more_repositories && wellFormed ? wanted : undefined);
}

/** A repository grant that acts as one of the user's tokens (ADR 29): its params and description. */
function actAsToken(grant, token) {
  const { login, host, account } = token.config;
  grant.params = { ...grant.params, credential: token.id, as: login, ...(host ? { account } : {}) };
  const whose = account === 'bot' ? `the user's bot on ${host}` : `the user's own ${host ? 'Forgejo' : 'GitHub'} token`;
  grant.description = `${grant.params.repo}: read, and push the session branch \`${grant.params.branch}\` and branches named after it, as ${login} (${whose}).`;
}

/** A new session's starting set given as grants, checked as the runtime does (`starting::build`): the grants to start with
 * and the repository of the first, or the reason it's refused. Model access and docs always come, GitHub with a repository. */
function buildStartingGrants(wanted, id) {
  const branch = `sloppod/${id.slice(0, 8)}`;
  const grants = [
    newGrant('model', {}, grantable.model),
    newGrant('docs', {}, grantable.docs),
  ];
  const has = (name) => grants.some((g) => g.capability === name);
  let repo = null;
  for (const want of wanted) {
    let name = String(want.capability ?? '').trim();
    if (want.params?.offered) {
      const adopted = adoptOffered(name, want.params.offered);
      if (adopted.error) return { error: adopted.error };
      name = adopted.definition.name;
    }
    if (want.credential && name !== 'repo') return { error: `only a repository grant names a credential, not ${name}` };
    if (name === 'repo') {
      const asked = String(want.params?.repo ?? '').trim();
      if (!asked) return { error: 'a repository grant names its repository in params.repo' };
      let found;
      let token;
      if (want.credential) {
        token = credentials.find((c) => c.id === want.credential && isRepoToken(c));
        if (!token) return { error: "that isn't one of your tokens for repositories" };
        found = tokenReaches(token, asked);
        if (!found) return { error: `the token ${token.name} doesn't reach ${asked}` };
      } else {
        found = availableRepos().find((r) => r.toLowerCase() === asked.toLowerCase());
        if (!found) return { error: `${asked} isn't accessible to your GitHub App` };
      }
      if (grants.some((g) => g.capability === 'repo' && g.params.repo === found)) return { error: `${found} is in the starting set twice` };
      const grant = newGrant('repo', { repo: found, access: 'rw', branch }, `${found}: read, and push the session branch \`${branch}\` and branches named after it.`);
      if (token) actAsToken(grant, token);
      grants.push(grant);
      repo ??= found;
    } else if (name === 'work') {
      const graph = workGraphs.find((g) => g.id === want.params?.graph);
      if (!graph) return { error: "that isn't one of your work graphs" };
      const level = want.params.level ?? 'track';
      if (!['read', 'track', 'plan'].includes(level)) return { error: '`level` is read, track or plan' };
      if (grants.some((g) => g.capability === 'work' && g.params.graph === graph.id)) return { error: `the work graph ${graph.name} is in the starting set twice` };
      grants.push(newGrant('work', { graph: graph.id, name: graph.name, level }, workDescription(graph, level)));
    } else if (has(name)) {
      // Asked for twice: once is enough.
    } else if (startingCapabilities().includes(name)) {
      grants.push(newGrant(name, {}, grantable[name]));
    } else {
      const definition = definitions.find((d) => d.name === name);
      if (!definition) {
        return { error: `a new session can start with ${startingCapabilities().join(', ')}, a repository, a work graph, or one of your own capabilities, not ${name}` };
      }
      grants.push(newGrant(name, { definition: definition.id, description: definition.description }, definition.description));
    }
  }
  if (repo && !forgeHost(repo) && !has('github')) grants.push(newGrant('github', {}, grantable.github));
  return { grants, repo, branch };
}

/** Has a session act on a repository with one of the user's tokens (ADR 29). */
function addRepoAs(res, session, body) {
  const token = credentials.find((c) => c.id === body.credential && isRepoToken(c));
  if (!token) return json(res, 400, { error: "that isn't one of your tokens for repositories" });
  const repo = tokenReaches(token, body.repo);
  if (!repo) return json(res, 400, { error: `the token ${token.name} doesn't reach ${body.repo}` });
  grantRepo(session, repo);
  const grant = session.data.grants.find((g) => g.capability === 'repo' && g.params.repo === repo);
  const login = token.config.login;
  actAsToken(grant, token);
  session.broadcast();
  void notifyAgent(
    session,
    `sloppod: the user gave this session write access to ${repo}, as ${login}.`,
    `Thanks, on ${repo} I now act as ${login}.`,
  );
  return json(res, 200, session.data);
}

/** Gives the session write access to another repository; the first one also becomes its `repo`. */
function grantRepo(session, repo) {
  if (!hasRepoGrant(session, repo)) {
    session.data.grants.push(
      newGrant(
        'repo',
        { repo, access: 'rw', branch: sessionBranch(session) },
        `${repo}: read, and push the session branch \`${sessionBranch(session)}\` and branches named after it.`,
      ),
    );
  }
  if (!session.data.repo) {
    session.data.repo = repo;
    session.data.branch = sessionBranch(session);
  }
  tagSessionRepo(session, repo);
  session.broadcast();
}

/**
 * A request for the user: a permission request or a question (form elicitation). Sent to every viewer, re-sent to
 * UIs that load the session while it's open; first answer wins. A blocking one belongs to the turn: the session
 * waits on it and cancelling the turn cancels it. An `ask_user` question isn't blocking.
 */
function requestFromUser(session, { method, params, toolCallId, cancelled, blocking = true }) {
  return new Promise((resolve) => {
    const pending = { method, params, toolCallId, cancelled, blocking, resolve, requests: new Map(), at: now() };
    session.pending.set(pending, pending);
    if (blocking) session.setPhase('waiting');
    else session.push();
    for (const conn of session.subscribers) sendPending(session, pending, conn);
  });
}

const requestPermission = (session, toolCall, options) =>
  requestFromUser(session, {
    method: 'session/request_permission',
    params: { sessionId: session.data.id, toolCall, options },
    toolCallId: toolCall.toolCallId,
    cancelled: { outcome: { outcome: 'cancelled' } },
  }).then((result) => result.outcome);

function sendPending(session, pending, conn) {
  const rpcId = conn.request(pending.method, pending.params, (message) => {
    if (!session.pending.has(pending)) return;
    resolvePending(session, pending, message.result ?? pending.cancelled);
  });
  pending.requests.set(conn, rpcId);
}

function resolvePending(session, pending, result) {
  session.pending.delete(pending);
  for (const [conn, requestId] of pending.requests) {
    conn.notify('_sloppod/permission_resolved', {
      sessionId: session.data.id,
      toolCallId: pending.toolCallId ?? null,
      requestId,
    });
  }
  pending.requests.clear();
  const blocked = [...session.pending.values()].some((other) => other.blocking);
  if (session.data.phase === 'waiting' && !blocked) session.setPhase('working');
  else session.push();
  pending.resolve(result);
}

async function runTurn(session, text, { echo = true, messageId, images = [], edits = null } = {}) {
  const turn = { cancelled: false, steers: [] };
  session.turn = turn;
  session.setPhase('working');
  if (echo) echoUser(session, text, { messageId, images, edits });
  if (!session.data.title) {
    const title = text.split('\n')[0].slice(0, 60);
    session.emit({ sessionUpdate: 'session_info_update', title, updatedAt: now() });
    session.data.title = title;
    session.broadcast();
  }
  try {
    await agentScript(session, turn, text);
    // Like a real agent, pick up messages that arrived after the last step instead of dropping them.
    while (turn.steers.length > 0) {
      const messageId = randomUUID();
      for (const piece of chunks(takeSteer(session, turn))) {
        session.emit({ sessionUpdate: 'agent_message_chunk', content: { type: 'text', text: piece }, messageId });
        await sleep(session.fast ? 0 : DELAY);
      }
    }
    return 'end_turn';
  } catch (error) {
    // Restarted (`/sessions/{id}/restart`): the runtime keeps the message for the next agent, and the prompt fails as
    // its link dropped.
    if (error === CANCELLED && turn.restarted) throw LINK_DROPPED;
    if (error === CANCELLED) {
      for (const params of [...session.log]) {
        const update = params.update;
        if (update.sessionUpdate === 'tool_call' && update.status !== 'completed' && !isFinished(session, update.toolCallId)) {
          session.emit({ sessionUpdate: 'tool_call_update', toolCallId: update.toolCallId, status: 'failed' });
        }
      }
      // As the runtime marks a stopped turn, for the user to resume (#406).
      session.emit({ sessionUpdate: 'notice', severity: 'info', title: 'Stopped', description: null, resume: true });
      return 'cancelled';
    }
    throw error;
  } finally {
    session.turn = null;
    if (sessions.has(session.data.id) && session.data.phase !== 'stopped') {
      session.setPhase('idle');
      startWaiting(session);
    }
    keepNotices(session, turn);
  }
}

/**
 * The agent's reply to the next message steered into `turn`. A notice is shown as the turn takes it, at a boundary,
 * as the runtime holds notices until one (#264), so it never lands in the middle of a reply.
 */
function takeSteer(session, turn) {
  const steer = turn.steers.shift();
  if (steer.notice) echoUser(session, steer.text, { notice: true });
  return steerReply(steer);
}

/**
 * Notices steered into a turn that ended before taking them, e.g. stopped mid-reply: the runtime keeps a notice until
 * the agent has it, so they're delivered again, as a turn of their own.
 */
function keepNotices(session, turn) {
  for (const steer of turn.steers.splice(0)) {
    if (steer.notice !== undefined) void notifyAgent(session, steer.text, steer.ack, steer.notice);
  }
}

/** What the agent says to a message steered into its turn: a notice's own reply, or an acknowledgement. */
const steerReply = ({ text, ack }) =>
  ack ?? `Got your message mid-turn: “${text}”. I'll take that into account for the rest of this turn.`;

function isFinished(session, toolCallId) {
  return session.log.some(
    ({ update }) =>
      update.toolCallId === toolCallId &&
      (update.status === 'completed' || update.status === 'failed'),
  );
}

async function agentScript(session, turn, prompt) {
  const delay = session.fast ? 0 : DELAY;
  const checkCancel = () => {
    if (turn.cancelled) throw CANCELLED;
  };
  const say = async (text, kind = 'agent_message_chunk') => {
    const messageId = randomUUID();
    for (const piece of chunks(text)) {
      session.emit({ sessionUpdate: kind, content: { type: 'text', text: piece }, messageId });
      await sleep(delay);
      checkCancel();
    }
  };
  // A step boundary: where a real agent would pick up steering messages.
  const step = async (n = 1) => {
    await sleep(delay * n);
    checkCancel();
    while (turn.steers.length > 0) await say(takeSteer(session, turn));
  };
  // As claude-agent-acp reports an MCP server's tool: titled "<server>: <tool>", its name `mcp__<server>__<tool>` in `_meta`.
  const tool = (fields) => {
    const mcp = /^mcp__(.+?)__(.+)$/.exec(fields.title ?? '');
    session.emit({
      sessionUpdate: 'tool_call',
      ...fields,
      ...(mcp ? { title: `${mcp[1]}: ${mcp[2]}`, _meta: { ...fields._meta, claudeCode: { toolName: fields.title } } } : {}),
    });
  };
  const update = (toolCallId, fields) => session.emit({ sessionUpdate: 'tool_call_update', toolCallId, ...fields });
  const plan = (statuses) =>
    session.emit({
      sessionUpdate: 'plan',
      entries: [
        { content: 'Read the reconnect code', priority: 'medium', status: statuses[0] },
        { content: 'Add exponential backoff', priority: 'high', status: statuses[1] },
        { content: 'Run the end-to-end tests', priority: 'medium', status: statuses[2] },
        { content: 'Push and propose a pull request', priority: 'low', status: statuses[3] },
      ],
    });

  // `mention work item <id>`: an `update_work` call on the item, then a reply naming it as a link, a bare id and in a
  // code span, beside an id that isn't an item.
  if (/^mention work item \S+/i.test(prompt)) {
    const item = prompt.match(/^mention work item (\S+)/i)[1];
    const id = randomUUID();
    tool({ toolCallId: id, title: 'mcp__sloppod__update_work', kind: 'other', status: 'pending', rawInput: { action: 'set_state', item, state: 'active' } });
    await step(1);
    update(id, { status: 'completed', content: [{ type: 'content', content: { type: 'text', text: `Done: ${item} [active] the item` } }] });
    await say(`Took [it](/work/${item}), that is ${item}, or \`${item}\`; 00000000-0000-4000-8000-000000000000 isn't one.`);
    return;
  }
  // A question, then a long reply: an answer given meanwhile waits for the reply to end (#420).
  if (/ask me, then keep talking/i.test(prompt)) {
    await step(1);
    const [question] = QUESTIONS;
    const askId = randomUUID();
    tool({ toolCallId: askId, title: 'mcp__sloppod__ask_user', kind: 'other', status: 'pending', rawInput: { questions: [question] } });
    void requestFromUser(session, {
      method: 'elicitation/create',
      params: { ...questionsToElicitation([question], session.data.id), _meta: { sloppod: { questionId: randomUUID() } } },
      cancelled: { action: 'cancel' },
      blocking: false,
    }).then((response) => {
      const answers = response.action === 'accept' ? summariseAnswers([question], response.content ?? {}) : [];
      if (answers.length) {
        void notifyAgent(session, `sloppod: the user answered your question:\n- ${question.question}: ${answers.join(' ')}`, `Thanks, going with that. ${answers.join(' ')}`);
      }
    });
    update(askId, { status: 'completed' });
    // Long enough to answer and stop in the middle of it: about 20 seconds, with no boundary in between.
    await say(Array.from({ length: 2400 }, (_, i) => `word${i}`).join(' '));
    return;
  }

  if (/ask_user/i.test(prompt)) {
    await step(1);
    // "twice" asks each question with a call of its own, so the second request waits behind the first.
    // "the same question twice" asks one question in two calls, as distinct questions that look alike.
    const asked = /same question twice/i.test(prompt) ? [QUESTIONS[0], QUESTIONS[0]] : /twice/i.test(prompt) ? QUESTIONS : [QUESTIONS[0]];
    for (const question of asked) {
      const askId = randomUUID();
      tool({ toolCallId: askId, title: 'mcp__sloppod__ask_user', kind: 'other', status: 'pending', rawInput: { questions: [question] } });
      void requestFromUser(session, {
        method: 'elicitation/create',
        // As the runtime sends an ask_user question: with its own id.
        params: { ...questionsToElicitation([question], session.data.id), _meta: { sloppod: { questionId: randomUUID() } } },
        cancelled: { action: 'cancel' },
        blocking: false,
      }).then((response) => {
        const answers = response.action === 'accept' ? summariseAnswers([question], response.content ?? {}) : [];
        const notice = answers.length
          ? `sloppod: the user answered your question:\n- ${question.question}: ${answers.join(' ')}`
          : `sloppod: the user dismissed your question without answering it:\n- ${question.question}`;
        void notifyAgent(session, notice, answers.length ? `Thanks, going with that. ${answers.join(' ')}` : "I'll use my own judgement then.");
      });
      update(askId, { status: 'completed' });
    }
    await say("I've asked you about the backoff; I'll carry on meanwhile.");
    // "and keep working" keeps the turn going for about 20 seconds, so a test can stop it however busy the machine is.
    if (/keep working/i.test(prompt)) await say(Array.from({ length: 2400 }, (_, i) => `word${i}`).join(' '));
    await step(4);
    await say('Done with the parts that don\'t depend on your answer.');
    return;
  }

  if (/long answer/i.test(prompt)) {
    // Several screens of output in one go, as a long agent message arrives.
    const messageId = randomUUID();
    for (let i = 0; i < 2000; i++) {
      session.emit({ sessionUpdate: 'agent_message_chunk', content: { type: 'text', text: 'word ' }, messageId });
    }
    await say('The end.');
    return;
  }

  if (/long history/i.test(prompt)) {
    // More updates than one page of history, so a reload starts partway through.
    const messageId = randomUUID();
    for (let i = 0; i < HISTORY_PAGE + 100; i++) {
      session.emit({ sessionUpdate: 'agent_message_chunk', content: { type: 'text', text: 'word ' }, messageId });
    }
    await say('The end.');
    return;
  }

  if (/many tool updates/i.test(prompt)) {
    // More updates than one page, every one of them to the same tool call: the page that opens renders shorter than the
    // view, so there is nothing to scroll and older history can only be reached by asking for what's above.
    const toolCallId = randomUUID();
    tool({ toolCallId, title: 'Shell', kind: 'execute', status: 'pending', rawInput: { command: 'npm test' } });
    for (let i = 0; i < HISTORY_PAGE - 1; i++) update(toolCallId, { status: 'in_progress' });
    return;
  }

  if (/long log with a run of tool calls/i.test(prompt)) {
    // More updates than one page, whose latest page begins inside a run of tool calls, with a long message after it: the
    // page before continues the run, which folds the row a reader is at under a tool call from the older page.
    const [first, second, third] = [randomUUID(), randomUUID(), randomUUID()];
    tool({ toolCallId: first, title: 'Shell', kind: 'execute', status: 'pending', rawInput: { command: 'npm run check' } });
    tool({ toolCallId: second, title: 'Shell', kind: 'execute', status: 'pending', rawInput: { command: 'npm run build' } });
    tool({ toolCallId: third, title: 'Shell', kind: 'execute', status: 'pending', rawInput: { command: 'npm test' } });
    for (let i = 0; i < HISTORY_PAGE - 3; i++) update(third, { status: 'in_progress' });
    const messageId = randomUUID();
    session.emit({ sessionUpdate: 'agent_message_chunk', content: { type: 'text', text: `word ${'word '.repeat(1200)}` }, messageId });
    session.emit({ sessionUpdate: 'agent_message_chunk', content: { type: 'text', text: 'The end.' }, messageId });
    return;
  }

  if (/long log with a tool call/i.test(prompt)) {
    // More updates than one page, and the latest page begins at a tool call: the row at the top of what a reader has is
    // then one a live turn can still write to, while the page before it is on its way.
    const toolCallId = randomUUID();
    tool({ toolCallId, title: 'Shell', kind: 'execute', status: 'pending', rawInput: { command: 'npm test' } });
    const messageId = randomUUID();
    for (let i = 0; i < HISTORY_PAGE - 2; i++) {
      session.emit({ sessionUpdate: 'agent_message_chunk', content: { type: 'text', text: 'word ' }, messageId });
    }
    await say('The end.');
    return;
  }

  if (/ask me/i.test(prompt)) {
    await step(2);
    await say('Before I start, a couple of questions.');
    const askId = randomUUID();
    tool({ toolCallId: askId, title: 'AskUserQuestion', kind: 'other', status: 'pending', rawInput: { questions: QUESTIONS } });
    const response = await requestFromUser(session, {
      method: 'elicitation/create',
      params: questionsToElicitation(QUESTIONS, session.data.id, askId),
      toolCallId: askId,
      cancelled: { action: 'cancel' },
    });
    if (response.action === 'cancel') {
      update(askId, { status: 'failed' });
      throw CANCELLED;
    }
    update(askId, { status: 'completed' });
    await step(1);
    if (response.action === 'decline') {
      await say("You skipped the questions, so I'll go with my own judgement.");
      return;
    }
    const answers = summariseAnswers(QUESTIONS, response.content ?? {});
    await say(answers.length ? `Thanks! ${answers.join(' ')}` : "Thanks, though you didn't pick anything.");
    return;
  }

  if (session.data.repo && /propose a stack/i.test(prompt)) {
    await step(2);
    const proposeId = randomUUID();
    tool({ toolCallId: proposeId, title: 'mcp__sloppod__propose_stack', kind: 'other', status: 'pending' });
    await step(2);
    const proposal = createStack(session);
    update(proposeId, {
      status: 'completed',
      content: [{ type: 'content', content: { type: 'text', text: `Proposal ${proposal.id} created and waiting for human review.` } }],
    });
    await say("I've proposed the change as a stack of two pull requests.");
    return;
  }

  if (session.data.repo && /tidy the issues/i.test(prompt)) {
    await step(2);
    const proposeId = randomUUID();
    tool({ toolCallId: proposeId, title: 'mcp__sloppod__propose_issue_updates', kind: 'other', status: 'pending' });
    await step(2);
    const proposal = createIssueUpdates(session);
    update(proposeId, {
      status: 'completed',
      content: [{ type: 'content', content: { type: 'text', text: `Proposal ${proposal.id} created and waiting for human review.` } }],
    });
    await say("I've proposed closing two finished issues and relabelling another.");
    return;
  }

  if (session.data.repo && /tidy one issue/i.test(prompt)) {
    await step(2);
    const proposeId = randomUUID();
    tool({ toolCallId: proposeId, title: 'mcp__sloppod__propose_issue_updates', kind: 'other', status: 'pending' });
    await step(2);
    const proposal = createIssueUpdates(session, [{ number: 65, comment: 'Superseded by #196.', close: 'duplicate' }]);
    update(proposeId, {
      status: 'completed',
      content: [{ type: 'content', content: { type: 'text', text: `Proposal ${proposal.id} created and waiting for human review.` } }],
    });
    await say("I've proposed closing one issue as a duplicate.");
    return;
  }

  if (session.data.repo && /merge it again/i.test(prompt)) {
    await step(2);
    createMerge(session);
    await say('My push changed the pull request, so sloppod proposed it to merge again.');
    return;
  }

  if (session.data.repo && /tidy the pull requests/i.test(prompt)) {
    await step(2);
    const proposeId = randomUUID();
    tool({ toolCallId: proposeId, title: 'mcp__sloppod__propose_pull_request_updates', kind: 'other', status: 'pending' });
    await step(2);
    const proposal = createPullRequestUpdates(session);
    update(proposeId, {
      status: 'completed',
      content: [{ type: 'content', content: { type: 'text', text: `Proposal ${proposal.id} created and waiting for human review.` } }],
    });
    await say("I've proposed closing a replaced draft and marking another ready.");
    return;
  }

  // The agent shows files (ADR 34): `Show: <path>, <path>, …`, each a `show_user` call; a `.png` is an image, anything
  // else a file to download. With `Show (retract): <path> | <reason>` it shows one, then takes it back (`retract_shown`);
  // with `Show (gone): <path>, …` it deletes them from its workspace afterwards, so only their copies are served.
  if (/^show( \((retract|gone)\))?:/i.test(prompt)) {
    const deletes = /^show \(gone\):/i.test(prompt);
    const [list, reason] = prompt.replace(/^show( \((retract|gone)\))?:\s*/i, '').split('|').map((t) => t.trim());
    let last;
    for (const path of list.split(',').map((p) => p.trim())) {
      await step(1);
      const id = randomUUID();
      // `:5173` is a port, with a title after it if one is given: `:5173 Dev server`.
      const port = path.match(/^:(\d+)\s*(.*)$/);
      const input = port ? { port: Number(port[1]), ...(port[2] ? { title: port[2] } : {}) } : { path };
      tool({ toolCallId: id, title: 'mcp__sloppod__show_user', kind: 'other', status: 'pending', rawInput: input });
      await step(1);
      last = port ? createShownPort(session, Number(port[1]), port[2] || undefined) : createShown(session, path);
      update(id, {
        status: 'completed',
        content: [{ type: 'content', content: { type: 'text', text: `Shown (shown ${last.id}). It's a card in the chat that the user can open or download; nothing waits on it.` } }],
      });
      if (deletes && !port) shownDeleted.add(last.id);
    }
    if (reason !== undefined) {
      await step(1);
      const retractId = randomUUID();
      tool({ toolCallId: retractId, title: 'mcp__sloppod__retract_shown', kind: 'other', status: 'pending', rawInput: { id: last.id, reason } });
      await step(1);
      Object.assign(last, { retracted_at: now(), retraction_reason: reason, kept: false });
      for (const p of publications.values()) if (p.shown_id === last.id) p.revoked_at ??= now();
      update(retractId, { status: 'completed', content: [{ type: 'content', content: { type: 'text', text: 'Retracted.' } }] });
      await say('I took that file back.');
      return;
    }
    await say('Those are the files.');
    return;
  }

  // The agent gives the user text to copy (#53): `Copy: <label> | <text>`, `\n` in the text standing for a line break.
  // With `Copy (retract): <label> | <text> | <reason>` it then takes it back (`retract_clipboard`).
  if (/^copy( \(retract\))?:/i.test(prompt)) {
    const [label, text, reason] = prompt.replace(/^copy( \(retract\))?:\s*/i, '').split('|').map((t) => t.trim().replaceAll('\\n', '\n'));
    await step(1);
    const id = randomUUID();
    const clip = randomUUID();
    tool({ toolCallId: id, title: 'mcp__sloppod__copy_to_clipboard', kind: 'other', status: 'pending', rawInput: { text, label } });
    await step(1);
    update(id, {
      status: 'completed',
      content: [{ type: 'content', content: { type: 'text', text: `Shown to the user as a card with a Copy button (clip ${clip}); it stays in the chat. Nothing waits on it.` } }],
    });
    if (reason !== undefined) {
      await step(1);
      const retractId = randomUUID();
      tool({ toolCallId: retractId, title: 'mcp__sloppod__retract_clipboard', kind: 'other', status: 'pending', rawInput: { id: clip, reason } });
      await step(1);
      update(retractId, { status: 'completed', content: [{ type: 'content', content: { type: 'text', text: 'Retracted.' } }] });
      await say('I took that command back.');
      return;
    }
    await say("That's the command to run.");
    return;
  }

  // The agent asks for a secret (ADR 36): `Ask for a secret`, a Kubernetes Secret sealed with sops to the recipient of
  // the default branch's `.sops.yaml`. The form seals in the browser; the runtime only ever gets the sealed file.
  if (/^ask for a secret/i.test(prompt)) {
    const callId = randomUUID();
    const input = {
      sealer: 'sops',
      path: 'clusters/main/oauth.sops.yaml',
      template:
        "apiVersion: v1\nkind: Secret\nmetadata:\n  name: oauth\n  namespace: auth\nstringData:\n  CLIENT_ID: dex\n  CLIENT_SECRET: '{{secret:CLIENT_SECRET}}'\n  CA: '{{secret:CA}}'\n",
      fields: [
        { name: 'CLIENT_SECRET', label: 'OAuth client secret', description: "From the provider's console, under Credentials" },
        { name: 'CA', label: 'CA certificate', multiline: true },
      ],
    };
    tool({ toolCallId: callId, title: 'mcp__sloppod__request_secret', kind: 'other', status: 'pending', rawInput: input });
    await step(1);
    const request = {
      id: randomUUID(),
      session_id: session.data.id,
      sealer: 'sops',
      repo: session.data.repo ?? 'bo0tzz/sloppod',
      path: input.path,
      format: 'yaml',
      template: input.template,
      fields: input.fields.map((field) => ({ multiline: false, encoding: 'plain', ...field })),
      keys: {
        keys: [SOPS_RECIPIENT],
        source: {
          description: '.sops.yaml on main, creation rule 1 (path_regex ^clusters/)',
          url: 'https://github.com/bo0tzz/sloppod/blob/0123456789abcdef0123456789abcdef01234567/.sops.yaml',
          commit: '0123456789abcdef0123456789abcdef01234567',
        },
        settings: { recipients: [SOPS_RECIPIENT], encrypted_regex: '^(data|stringData)$' },
      },
      state: 'open',
      created_at: now(),
    };
    secretRequests.set(request.id, request);
    broadcastSecretRequest(request);
    update(callId, {
      status: 'completed',
      content: [{ type: 'content', content: { type: 'text', text: `Asked (secret request ${request.id}). The sealed file arrives later.` } }],
    });
    await say("I've asked for the client secret; I'll commit the sealed file once it's here.");
    return;
  }

  // The agent highlights something for the user, one call for each of the texts after `Highlight:`, split by |.
  // With `Highlight (codex):` the calls are reported as codex-acp does: its own title, the input wrapped with the server and
  // tool, and the result as `rawOutput` rather than content.
  // A turn whose tool calls have thoughts between them, as agents interleave them (#446): `Think between tools`.
  if (/^think between tools/i.test(prompt)) {
    const read = async (name) => {
      const id = randomUUID();
      tool({ toolCallId: id, title: `Read ${name}`, kind: 'read', status: 'pending', rawInput: { file_path: name } });
      await step(1);
      update(id, { status: 'completed' });
    };
    await say('First, a look at the layout.', 'agent_thought_chunk');
    await read('src/one.ts');
    await say('That points at two.', 'agent_thought_chunk');
    await read('src/two.ts');
    await say('And then three.', 'agent_thought_chunk');
    await read('src/three.ts');
    await say('That is enough to answer.', 'agent_thought_chunk');
    await say('Here is the answer.');
    return;
  }
  // A turn with several tool calls in a row between two messages (#446): `Use several tools`. With `and a highlight` a
  // highlight and a failed call come among them; with `and an image` a screenshot the agent read; with `slowly` the last
  // call runs a while before it completes.
  if (/^use several tools/i.test(prompt)) {
    await say('Looking at a few files.');
    const read = async (name, fields = {}) => {
      const id = randomUUID();
      tool({ toolCallId: id, title: `Read ${name}`, kind: 'read', status: 'pending', rawInput: { file_path: name } });
      await step(1);
      update(id, { status: 'completed', ...fields });
    };
    await read('src/one.ts');
    await read('src/two.ts');
    await read('src/three.ts');
    if (/and a highlight/i.test(prompt)) {
      const text = 'The answer is in src/three.ts';
      const highlightId = randomUUID();
      tool({ toolCallId: highlightId, title: 'mcp__sloppod__highlight', kind: 'other', status: 'pending', rawInput: { text } });
      await step(1);
      const highlight = createHighlight(session, text);
      update(highlightId, {
        status: 'completed',
        content: [{ type: 'content', content: { type: 'text', text: `Highlighted (highlight ${highlight.id}). Nothing waits on it.` } }],
      });
      const failedId = randomUUID();
      tool({ toolCallId: failedId, title: 'Read src/missing.ts', kind: 'read', status: 'pending', rawInput: { file_path: 'src/missing.ts' } });
      await step(1);
      update(failedId, { status: 'failed' });
    }
    if (/and an image/i.test(prompt)) {
      // A one-pixel PNG, and an image by URL, which isn't loaded.
      const data = 'iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR4nGP4z8DwHwAFAAH/iZk9HQAAAABJRU5ErkJggg==';
      await read('screenshot.png', {
        content: [
          { type: 'content', content: { type: 'image', data, mimeType: 'image/png' } },
          { type: 'content', content: { type: 'image', data: '', mimeType: '', uri: 'https://evil.example/shot.png' } },
        ],
      });
    }
    await read('src/four.ts');
    if (/slowly/i.test(prompt)) {
      const id = randomUUID();
      tool({ toolCallId: id, title: 'Read src/slow.ts', kind: 'read', status: 'in_progress', rawInput: { file_path: 'src/slow.ts' } });
      await sleep(2500);
      update(id, { status: 'completed' });
    } else {
      await read('src/five.ts');
    }
    await say('That is all of it.');
    return;
  }
  // With `Highlight (retry):` a first call fails and is tried again; the result of the second says nothing of which highlight it made.
  // With `Highlight (retract): <text> | <reason>` the agent highlights, then takes it back (`retract_highlight`).
  if (/^highlight \(retract\):/i.test(prompt)) {
    const [text, reason] = prompt.replace(/^highlight \(retract\):\s*/i, '').split('|').map((t) => t.trim());
    const highlightId = randomUUID();
    tool({ toolCallId: highlightId, title: 'mcp__sloppod__highlight', kind: 'other', status: 'pending', rawInput: { text } });
    await step(1);
    const highlight = createHighlight(session, text);
    update(highlightId, {
      status: 'completed',
      content: [{ type: 'content', content: { type: 'text', text: `Highlighted (highlight ${highlight.id}). It stays in the user's list until they mark it seen; nothing waits on it.` } }],
    });
    const retractId = randomUUID();
    tool({ toolCallId: retractId, title: 'mcp__sloppod__retract_highlight', kind: 'other', status: 'pending', rawInput: { id: highlight.id, reason } });
    await step(1);
    highlight.retracted_at = now();
    highlight.retraction_reason = reason;
    broadcastHighlight(highlight);
    update(retractId, { status: 'completed', content: [{ type: 'content', content: { type: 'text', text: 'Retracted: it leaves the user\'s list.' } }] });
    await say('Done.');
    return;
  }
  // With `Retract the highlight: <reason>` the agent takes back the session's open highlight (`retract_highlight`), as
  // it may while the user has put it off (#467): snoozing isn't seeing it.
  if (/^retract the highlight:/i.test(prompt)) {
    const reason = prompt.replace(/^retract the highlight:\s*/i, '').trim();
    const open = [...highlights.values()].filter((h) => h.session_id === session.data.id && !h.seen_at && !h.retracted_at).at(-1);
    const retractId = randomUUID();
    tool({ toolCallId: retractId, title: 'mcp__sloppod__retract_highlight', kind: 'other', status: 'pending', rawInput: { id: open?.id, reason } });
    await step(1);
    if (open) {
      open.retracted_at = now();
      open.retraction_reason = reason;
      broadcastHighlight(open);
    }
    update(retractId, {
      status: open ? 'completed' : 'failed',
      content: [{ type: 'content', content: { type: 'text', text: open ? "Retracted: it leaves the user's list." : 'no such highlight of yours' } }],
    });
    await say('Done.');
    return;
  }
  // With `Withdraw the question: <reason>` the agent asks a question, then takes it back (`withdraw_question`): it closes
  // without an answer, nothing is sent to the agent, and the chat says so.
  if (/^withdraw the question:/i.test(prompt)) {
    const reason = prompt.replace(/^withdraw the question:\s*/i, '').trim();
    const [question] = QUESTIONS;
    const askId = randomUUID();
    tool({ toolCallId: askId, title: 'mcp__sloppod__ask_user', kind: 'other', status: 'pending', rawInput: { questions: [question] } });
    void requestFromUser(session, {
      method: 'elicitation/create',
      params: { ...questionsToElicitation([question], session.data.id), _meta: { sloppod: { questionId: randomUUID() } } },
      cancelled: { action: 'cancel' },
      blocking: false,
    });
    update(askId, { status: 'completed' });
    await step(2);
    const pending = [...session.pending.values()].at(-1);
    if (pending) resolvePending(session, pending, { action: 'cancel' });
    const withdrawId = randomUUID();
    tool({ toolCallId: withdrawId, title: 'mcp__sloppod__withdraw_question', kind: 'other', status: 'pending' });
    session.emit({ sessionUpdate: 'notice', severity: 'info', title: `Withdrawn: ${reason}`, description: `The agent took back its question: ${question.question}` });
    update(withdrawId, { status: 'completed' });
    await say('Done.');
    return;
  }
  if (/^highlight \(retry\):/i.test(prompt)) {
    const text = prompt.replace(/^highlight \(retry\):\s*/i, '').trim();
    const failedId = randomUUID();
    tool({ toolCallId: failedId, title: 'mcp__sloppod__highlight', kind: 'other', status: 'pending', rawInput: { text } });
    await step(1);
    update(failedId, { status: 'failed', content: [{ type: 'content', content: { type: 'text', text: 'The runtime could not be reached.' } }] });
    const retryId = randomUUID();
    tool({ toolCallId: retryId, title: 'mcp__sloppod__highlight', kind: 'other', status: 'pending', rawInput: { text } });
    await step(1);
    createHighlight(session, text);
    update(retryId, { status: 'completed', content: [{ type: 'content', content: { type: 'text', text: 'Highlighted.' } }] });
    await say('Done.');
    return;
  }
  if (/^highlight( \(codex\))?:/i.test(prompt)) {
    const codex = /^highlight \(codex\):/i.test(prompt);
    for (const text of prompt.replace(/^highlight( \(codex\))?:\s*/i, '').split('|').map((t) => t.trim()).filter(Boolean)) {
      const highlightId = randomUUID();
      tool(
        codex
          ? { toolCallId: highlightId, title: 'mcp.sloppod.highlight', kind: 'execute', status: 'in_progress', rawInput: { server: 'sloppod', tool: 'highlight', arguments: { text } } }
          : { toolCallId: highlightId, title: 'mcp__sloppod__highlight', kind: 'other', status: 'pending', rawInput: { text } },
      );
      await step(1);
      const highlight = createHighlight(session, text);
      const result = `Highlighted (highlight ${highlight.id}). It stays in the user's list until they mark it seen; nothing waits on it.`;
      update(
        highlightId,
        codex
          ? { status: 'completed', rawInput: { server: 'sloppod', tool: 'highlight', arguments: { text } }, rawOutput: { result: { content: [{ type: 'text', text: result }], structuredContent: null }, error: null } }
          : { status: 'completed', content: [{ type: 'content', content: { type: 'text', text: result } }] },
      );
    }
    await say('Done.');
    return;
  }

  if (session.data.repo && /file issues/i.test(prompt)) {
    await step(2);
    const proposeId = randomUUID();
    tool({ toolCallId: proposeId, title: 'mcp__sloppod__propose_issues', kind: 'other', status: 'pending' });
    await step(2);
    // With `File issues for sloppod with body: <text>`, one issue with that body, for what the sanitizer does to hostile text.
    const body = prompt.match(/file issues for sloppod with body:([\s\S]*)/i)?.[1];
    const proposal = createIssues(session, body === undefined ? undefined : [{ title: 'Hostile', body, labels: [] }]);
    update(proposeId, {
      status: 'completed',
      content: [{ type: 'content', content: { type: 'text', text: `Proposal ${proposal.id} created and waiting for human review.` } }],
    });
    await say("I've proposed three issues for the backlog. They're filed once you approve them.");
    return;
  }

  // The supervisor's count of the agent's running commands (#413), which the runtime puts on the session.
  if (/in the background/i.test(prompt)) {
    await step(2);
    await say("I've started the tests and a build in the background; I'll look at them when they finish.");
    session.data.commands = 2;
    session.data.command_lines = ['cargo test --workspace', 'npm run build'];
    session.broadcast();
    return;
  }

  if (/background work is done/i.test(prompt)) {
    await step(2);
    session.data.commands = 0;
    session.data.command_lines = [];
    session.broadcast();
    await say('Both finished: the tests pass and the build is fine.');
    return;
  }

  if (/plan the work/i.test(prompt)) {
    await step(2);
    const graph = workGraphs[0];
    const [parent, moving, dropping] = itemsOf(graph.id).slice(-3);
    if (!dropping) {
      await say('The work graph needs three items before I can plan anything.');
      return;
    }
    const proposal = {
      id: randomUUID(),
      session_id: session.data.id,
      kind: 'sloppod.work.plan',
      status: 'pending',
      payload: {
        graph: graph.id,
        graph_name: graph.name,
        changes: [
          { item: moving.id, title: moving.title, action: 'move', parent_id: parent.id, after: null },
          { item: dropping.id, title: dropping.title, action: 'drop' },
          { item: parent.id, title: parent.title, action: 'mark_unattended', description: parent.description },
        ],
        reason: 'The parser comes first now, and the old exporter is superseded.',
      },
      summary: `3 changes to the work graph ${graph.name}`,
      created_at: now(),
    };
    proposals.set(proposal.id, proposal);
    broadcastProposal(proposal);
    await say("I've proposed a change to the plan.");
    return;
  }

  // A kind this UI doesn't render: it reads by the summary the runtime gives every proposal.
  if (/propose something new/i.test(prompt)) {
    await step(2);
    const proposal = {
      id: randomUUID(),
      session_id: session.data.id,
      kind: 'sloppod.example.future',
      status: 'pending',
      payload: { thing: 'a widget' },
      summary: 'a widget for the future',
      created_at: now(),
    };
    proposals.set(proposal.id, proposal);
    broadcastProposal(proposal);
    await say("I've proposed something this UI hasn't seen before.");
    return;
  }

  if (/act as me on (\S+)/i.test(prompt)) {
    const repo = prompt.match(/act as me on (\S+)/i)[1];
    const reason = "sloppod's GitHub App isn't installed there.";
    await step(2);
    const token = credentials.find((c) => isRepoToken(c) && c.config.account !== 'bot' && c.config.repositories.includes(repo));
    if (!token) {
      await say(`None of your own tokens reach **${repo}**, so I can't ask to act as you there.`);
      return;
    }
    const proposal = {
      id: randomUUID(),
      session_id: session.data.id,
      kind: 'sloppod.repo.act_as_owner',
      status: 'pending',
      payload: { repo, reason, branch: sessionBranch(session), credential: token.id, login: token.config.login },
      created_at: now(),
    };
    proposals.set(proposal.id, proposal);
    broadcastProposal(proposal);
    await say(`I've asked to act as you on **${repo}**. I'll carry on once you approve it.`);
    return;
  }

  if (/propose a skill/i.test(prompt)) {
    await step(2);
    const script = /again/i.test(prompt) ? 'git tag "v$1" && git push --tags\n' : 'git tag "v$1"\n';
    const contents = [
      { path: 'SKILL.md', content: '---\nname: release\ndescription: Cuts a release of this repository.\n---\n\nRun `scripts/release.sh <version>`.\n', executable: false },
      { path: 'scripts/release.sh', content: script, executable: true },
    ];
    const proposal = {
      id: randomUUID(),
      session_id: session.data.id,
      kind: 'sloppod.skill.save',
      status: 'pending',
      payload: proposedSkill(contents, 'You cut releases by hand every week; this does it the same way each time.'),
      summary: 'skill release',
      created_at: now(),
    };
    proposals.set(proposal.id, proposal);
    broadcastProposal(proposal);
    await say("I've proposed a **release** skill.");
    return;
  }

  // `Publish site: <path>` shows the page and proposes publishing its directory with it (`propose_publish {site: true}`).
  if (/^publish site:/i.test(prompt)) {
    const path = prompt.replace(/^publish site:\s*/i, '').trim();
    await step(1);
    const file = createShown(session, path);
    const snapshot = randomUUID();
    const files = {
      [file.name]: { type: 'text/html', bytes: Buffer.from('<link rel="stylesheet" href="style.css"><p id="styled">site</p>') },
      'style.css': { type: 'text/css', bytes: Buffer.from('#styled { color: rgb(1, 2, 3) }') },
    };
    snapshots.set(snapshot, { bytes: files[file.name].bytes, type: 'text/html', name: file.name, files });
    const size = Object.values(files).reduce((sum, f) => sum + f.bytes.length, 0);
    const proposal = {
      id: randomUUID(),
      session_id: session.data.id,
      kind: 'sloppod.shown.publish',
      status: 'pending',
      payload: { shown: file.id, snapshot, name: file.name, content_type: 'text/html', size, site: true, files: 2, update: false },
      summary: `publishing the site at ${file.name} (2 files) at a public link`,
      created_at: now(),
    };
    proposals.set(proposal.id, proposal);
    broadcastProposal(proposal);
    await say("I've proposed publishing the site.");
    return;
  }

  // `Publish: <path>` shows the file and proposes publishing it (`show_user {path, publish: true}`).
  if (/^publish:/i.test(prompt)) {
    const path = prompt.replace(/^publish:\s*/i, '').trim();
    await step(1);
    const id = randomUUID();
    tool({ toolCallId: id, title: 'mcp__sloppod__show_user', kind: 'other', status: 'pending', rawInput: { path, publish: true } });
    await step(1);
    const file = createShown(session, path);
    const live = [...publications.values()].find((p) => p.shown_id === file.id && !p.revoked_at);
    const proposal = {
      id: randomUUID(),
      session_id: session.data.id,
      kind: 'sloppod.shown.publish',
      status: 'pending',
      payload: { shown: file.id, snapshot: freezeShown(file), name: file.name, content_type: file.content_type, size: file.size, update: live !== undefined,
        // As the runtime with no publish host of its own: the mock's HTML has a `<script>`, which won't run at the link.
        scripts_off: file.content_type === 'text/html' },
      summary: `publishing ${file.name} at a public link`,
      created_at: now(),
    };
    proposals.set(proposal.id, proposal);
    update(id, {
      status: 'completed',
      content: [{ type: 'content', content: { type: 'text', text: `Shown (shown ${file.id}). It's a card in the chat. Proposal ${proposal.id} created to publish it at a public link.` } }],
    });
    broadcastProposal(proposal);
    await say("I've shown the file and proposed publishing it.");
    return;
  }

  if (/propose a new tag/i.test(prompt)) {
    await step(2);
    const proposal = {
      id: randomUUID(),
      session_id: session.data.id,
      kind: 'sloppod.tag.create',
      status: 'pending',
      payload: { name: 'photos', reason: 'This session is about Immich, and none of your tags says so.' },
      summary: 'creating the tag photos and tagging the session with it',
      created_at: now(),
    };
    proposals.set(proposal.id, proposal);
    broadcastProposal(proposal);
    await say("You have no tag that fits, so I've proposed **photos**.");
    return;
  }

  if (/ask for a host/i.test(prompt)) {
    await step(2);
    const proposal = {
      id: randomUUID(),
      session_id: session.data.id,
      kind: 'sloppod.grant.request',
      status: 'pending',
      payload: {
        capability: 'host',
        params: { host: 'git.example.com' },
        description: hostDescription('git.example.com'),
        reason: "Cloning from git.example.com fails: it doesn't resolve.",
        expires_at: null,
        scope: 'session',
      },
      summary: 'the grant of host git.example.com for this session',
      created_at: now(),
    };
    proposals.set(proposal.id, proposal);
    broadcastProposal(proposal);
    await say("I've asked for **git.example.com**. I'll carry on once you approve it.");
    return;
  }

  if (/ask for packages/i.test(prompt)) {
    await step(2);
    const proposal = {
      id: randomUUID(),
      session_id: session.data.id,
      kind: 'sloppod.grant.request',
      status: 'pending',
      payload: {
        capability: 'packages',
        params: {},
        description: grantable.packages,
        reason: "`npm ci` fails: registry.npmjs.org doesn't resolve.",
        expires_at: new Date(Date.now() + 2 * 3600 * 1000).toISOString(),
      },
      summary: 'the grant of packages',
      created_at: now(),
    };
    proposals.set(proposal.id, proposal);
    broadcastProposal(proposal);
    await say("I've asked for **packages**. I'll carry on once you approve it.");
    return;
  }

  if (!session.data.repo && /request a repository/i.test(prompt)) {
    const repo = botRepos().find((name) => prompt.includes(name)) ?? availableRepos().at(-1) ?? REPOS.at(-1);
    const reason = 'The change you asked for lives in that repository, and this session has none yet.';
    await step(2);
    await say("This session has no repository yet, so I'll ask for write access to one.");
    const requestId = randomUUID();
    tool({
      toolCallId: requestId,
      title: 'mcp__sloppod__request_repository',
      kind: 'other',
      status: 'pending',
      rawInput: { repo, reason },
    });
    await step(2);
    const proposal = createRepoGrant(session, repo, reason);
    update(requestId, {
      status: 'completed',
      content: [{ type: 'content', content: { type: 'text', text: `Proposal ${proposal.id} created and waiting for human review.` } }],
    });
    await say(`I've asked for write access to **${repo}**. I'll carry on once you approve it.`);
    return;
  }

  await step(3);
  await say(
    `The request is: “${prompt.trim().slice(0, 200)}”. Before changing anything I should read how the socket reconnects today, then add backoff and run the tests.`,
    'agent_thought_chunk',
  );
  plan(['in_progress', 'pending', 'pending', 'pending']);
  await step(2);
  await say("I'll start by reading the connection code to see how reconnects work today.");
  await step(2);

  const readId = randomUUID();
  tool({
    toolCallId: readId,
    title: `Read ${FILE}`,
    kind: 'read',
    status: 'pending',
    locations: [{ path: `/workspace/sloppod/${FILE}`, line: 40 }],
    rawInput: { file_path: `/workspace/sloppod/${FILE}` },
  });
  await step(2);
  update(readId, { status: 'in_progress' });
  await step(2);
  update(readId, {
    status: 'completed',
    content: [{ type: 'content', content: { type: 'text', text: '```ts\n' + OLD_SNIPPET + '\n```' } }],
  });
  plan(['completed', 'in_progress', 'pending', 'pending']);
  await step(2);

  await say(
    'Reconnects use a **fixed one-second delay**, so a runtime restart gets hammered. I’ll switch to exponential backoff, capped at ten seconds:\n\n- start at 500 ms\n- double on every failed attempt\n- reset once a `session/load` succeeds',
  );
  await step(2);

  const editId = randomUUID();
  const editCall = {
    toolCallId: editId,
    title: `Edit ${FILE}`,
    kind: 'edit',
    status: 'pending',
    content: [{ type: 'diff', path: `/workspace/sloppod/${FILE}`, oldText: OLD_SNIPPET, newText: NEW_SNIPPET }],
    locations: [{ path: `/workspace/sloppod/${FILE}`, line: 40 }],
  };
  tool(editCall);
  let allowed = true;
  if (!session.alwaysAllow) {
    const outcome = await requestPermission(session, editCall, [
      { optionId: 'allow', name: 'Allow', kind: 'allow_once' },
      { optionId: 'allow_always', name: 'Always allow', kind: 'allow_always' },
      { optionId: 'reject', name: 'Reject', kind: 'reject_once' },
    ]);
    checkCancel();
    if (outcome.outcome !== 'selected') throw CANCELLED;
    allowed = outcome.optionId !== 'reject';
    if (outcome.optionId === 'allow_always') session.alwaysAllow = true;
  }
  if (!allowed) {
    update(editId, { status: 'failed' });
    await step(1);
    await say("Understood, I won't make that edit. Let me know how you'd like to approach it instead.");
    plan(['completed', 'pending', 'pending', 'pending']);
    return;
  }
  update(editId, { status: 'in_progress' });
  await step(2);
  update(editId, { status: 'completed' });
  plan(['completed', 'completed', 'in_progress', 'pending']);
  await step(2);

  const testId = randomUUID();
  tool({
    toolCallId: testId,
    title: 'npm test -- reconnect',
    kind: 'execute',
    status: 'in_progress',
    rawInput: { command: 'npm test -- reconnect', description: 'Run the reconnect tests' },
  });
  await step(8);
  update(testId, {
    status: 'completed',
    content: [{ type: 'content', content: { type: 'text', text: '```console\n' + TEST_OUTPUT + '\n```' } }],
  });
  plan(['completed', 'completed', 'completed', 'in_progress']);
  await step(2);

  if (!session.data.repo) {
    plan(['completed', 'completed', 'completed', 'completed']);
    await say("Done. The tests pass. This session has no repository, so there's nothing to push or propose.");
    return;
  }

  const pushId = randomUUID();
  tool({
    toolCallId: pushId,
    title: `git push origin ${session.data.branch}`,
    kind: 'execute',
    status: 'in_progress',
    content: [{ type: 'terminal', terminalId: pushId }],
    _meta: { terminal_info: { terminal_id: pushId } },
  });
  await step(3);
  update(pushId, {
    status: 'completed',
    _meta: {
      terminal_output: {
        terminal_id: pushId,
        data: `To ${repoUrl(session.data.repo)}.git\n * [new branch]      ${session.data.branch} -> ${session.data.branch}\n`,
      },
      terminal_exit: { terminal_id: pushId, exit_code: 0, signal: null },
    },
  });
  await step(2);

  const proposeId = randomUUID();
  tool({ toolCallId: proposeId, title: 'Propose pull request', kind: 'other', status: 'in_progress' });
  await step(2);
  const proposal = createProposal(session, { draft: /propose a draft/i.test(prompt), skipped: /past the review cap/i.test(prompt) });
  update(proposeId, {
    status: 'completed',
    content: [{ type: 'content', content: { type: 'text', text: `Proposal ${proposal.id} is pending review.` } }],
  });
  plan(['completed', 'completed', 'completed', 'completed']);
  await step(2);
  await say(
    `Done. The tests pass and I've proposed a pull request, **${proposal.payload.title}**, from \`${session.data.branch}\`. It opens once you approve it.`,
  );
}

/** A review that asked for changes once, then passed: what a proposal looks like when it reaches the user. */
function addReview(proposal) {
  const created = now();
  const reviewer = new MockSession({
    id: randomUUID(),
    title: `Review: ${proposal.payload.title}`,
    repo: proposal.payload.repo,
    branch: null,
    grants: [],
    phase: 'parked',
    agent: 'codex',
    kind: 'review',
    review: 'off',
    created_at: created,
    updated_at: created,
    active_at: created,
  });
  sessions.set(reviewer.data.id, reviewer);
  proposal.review_session_id = reviewer.data.id;
  reviews.set(proposal.id, [
    {
      round: 1,
      head_sha: sha(),
      verdict: 'changes',
      summary: 'The backoff works, but it never resets.',
      findings: [
        {
          id: '1.1',
          severity: 'p1',
          category: 'reliability',
          title: 'The backoff never resets',
          path: FILE,
          line: 12,
          explanation: 'After any run of failed reconnects, every later reconnect waits the full 10 s.',
          suggested_fix: 'Reset the attempt counter after a successful session/load.',
        },
        { id: '1.2', severity: 'p2', category: 'tests', title: 'No test covers the cap', explanation: 'Nothing checks the 10 s cap.' },
      ],
      resolved: [],
      created_at: now(),
      finished_at: now(),
    },
    {
      round: 2,
      head_sha: sha(),
      replies: 'Reset it after a successful session/load. The cap is a constant; a test would only restate it.',
      verdict: 'pass',
      summary: 'The reset is in place, and the reply about the cap is fair.',
      findings: [],
      resolved: ['1.1', '1.2'],
      created_at: now(),
      finished_at: now(),
    },
  ]);
}

/** `{as}` when the session acts on `repo` with one of the user's tokens (ADR 29), as the runtime adds it, with whose
 * `account` it is for a Forgejo's. */
function actingAs(session, repo) {
  const grant = session.data.grants.find((g) => g.capability === 'repo' && g.params.repo === repo && g.params.as);
  return grant ? { as: grant.params.as, ...(grant.params.account ? { account: grant.params.account } : {}) } : {};
}

function createProposal(session, { draft = false, skipped = false } = {}) {
  const oldFile = `export class AcpConnection {\n  #timer: ReturnType<typeof setTimeout> | undefined;\n\n  connect() {\n    // …\n  }\n\n${OLD_SNIPPET}\n}\n`;
  const newFile = `const MAX_BACKOFF_MS = 10_000;\n\nexport class AcpConnection {\n  #timer: ReturnType<typeof setTimeout> | undefined;\n  #attempt = 0;\n\n  connect() {\n    // …\n  }\n\n${NEW_SNIPPET}\n}\n`;
  const testFile = `import { expect, test } from '@playwright/test';\n\ntest('reconnects after the socket drops', async ({ page }) => {\n  await page.goto('/');\n  await expect(page.getByTestId('reconnecting')).toBeHidden();\n});\n`;
  const diff = [
    formatPatch({ ...structuredPatch(`a/${FILE}`, `b/${FILE}`, oldFile, newFile, '', '', { context: 3 }), isGit: true }),
    formatPatch({
      ...structuredPatch('/dev/null', 'b/ui/tests/reconnect.spec.ts', '', testFile, '', '', { context: 3 }),
      isGit: true,
      isCreate: true,
    }),
  ].join('');

  const id = randomUUID();
  const proposal = {
    id,
    session_id: session.data.id,
    kind: 'github.pr.create',
    status: 'pending',
    payload: {
      repo: session.data.repo,
      base: 'main',
      head: session.data.branch,
      title: 'Reconnect the ACP socket with exponential backoff',
      body: 'Reconnects used a fixed one-second delay, which hammers a restarting runtime.\n\n## Changes\n\n- Back off exponentially from 500 ms, capped at 10 s\n- Reset the backoff after a successful `session/load`\n- Add an end-to-end test for reconnecting',
      draft,
      auto_merge: true,
      ...actingAs(session, session.data.repo),
    },
    created_at: now(),
    diff,
    commits: [
      { sha: sha(), message: 'Back off exponentially when reconnecting\n\nCapped at ten seconds.' },
      { sha: sha(), message: 'Test reconnecting after the socket drops' },
    ],
  };
  if (session.data.review === 'required') addReview(proposal);
  // Sent on after its last review round: no review covers this version (ADR 24).
  if (skipped) proposal.review_skipped = true;
  proposals.set(id, proposal);
  broadcastProposal(proposal);
  applyStandingApproval(proposal);
  return proposal;
}

function createRepoGrant(session, repo, reason) {
  const bot = botOf(repo);
  const proposal = {
    id: randomUUID(),
    session_id: session.data.id,
    kind: 'sloppod.repo.grant',
    status: 'pending',
    payload: { repo, reason, branch: sessionBranch(session), ...(bot ? { credential: bot.id, login: bot.config.login } : {}) },
    created_at: now(),
  };
  proposals.set(proposal.id, proposal);
  broadcastProposal(proposal);
  applyStandingApproval(proposal);
  return proposal;
}

function createIssues(session, issues) {
  const proposal = {
    id: randomUUID(),
    session_id: session.data.id,
    kind: 'github.issue.create',
    status: 'pending',
    payload: {
      repo: session.data.repo,
      issues: issues ?? [
        { title: 'Steers should land at the next tool boundary', body: 'Steering interrupts the running generation.', labels: ['dogfood'] },
        {
          title: 'Fail fast on blocked egress',
          body: 'Blocked connections hang until the client times out.',
          labels: ['dogfood', 'enforcement'],
          work: { graph: '0192f000-0000-7000-8000-000000000001', item: '0192f000-0000-7000-8000-0000000000aa', role: 'completes' },
        },
        { title: 'Show the version in the UI', body: '', labels: [] },
      ],
    },
    created_at: now(),
  };
  proposals.set(proposal.id, proposal);
  broadcastProposal(proposal);
  applyStandingApproval(proposal);
  return proposal;
}

/** What the mock's issues say now, for the detail of an update to them, as the runtime loads it (#289). */
const MOCK_ISSUES = {
  100: { title: 'Reconnect drops the session', body: 'A dropped connection ends the session instead of reconnecting.' },
  65: { title: 'Double notices about the same proposal', body: 'A decided proposal can be reported twice.' },
  59: { title: 'Startup failures are only in the logs', body: 'A pod that fails to start says nothing.\n\nToday it only shows in the logs.' },
};

function createIssueUpdates(session, updates = []) {
  const wanted = updates.length
    ? updates
    : [
        { number: 100, comment: 'Fixed by #148.', close: 'completed', remove_labels: ['priority'] },
        { number: 65, comment: 'Superseded by #196.', close: 'duplicate' },
        {
          number: 59,
          add_labels: ['priority'],
          title: 'Startup failures show in the UI',
          body: 'A pod that fails to start says why in the UI.\n\nToday it only shows in the logs.',
        },
      ];
  const proposal = {
    id: randomUUID(),
    session_id: session.data.id,
    kind: 'github.issue.update',
    status: 'pending',
    payload: { repo: session.data.repo, updates: wanted },
    // Like the runtime's detail: every issue the updates touch, as it is now, each once.
    current: [...new Set(wanted.map((update) => update.number))].map((number) => ({ number, ...MOCK_ISSUES[number] })),
    created_at: now(),
  };
  proposals.set(proposal.id, proposal);
  broadcastProposal(proposal);
  applyStandingApproval(proposal);
  return proposal;
}

function createPullRequestUpdates(session) {
  const proposal = {
    id: randomUUID(),
    session_id: session.data.id,
    kind: 'github.pr.update',
    status: 'pending',
    payload: {
      repo: session.data.repo,
      updates: [
        { number: 96, comment: 'Replaced by #99.', close: true, remove_labels: ['wip'] },
        {
          number: 97,
          reopen: true,
          ready: true,
          title: 'Show why a pod fails to start',
          body: 'A pod that fails to start says why in the UI.\n\nCloses #59.',
        },
      ],
    },
    // Like the runtime's detail: every pull request the updates touch, as it is now.
    current: [
      {
        number: 96,
        title: 'Rework the pod failure messages',
        body: 'Says which container failed, and why.',
      },
      {
        number: 97,
        title: 'WIP: pod failures',
        body: 'A pod that fails to start says why in the UI.',
      },
    ],
    created_at: now(),
  };
  proposals.set(proposal.id, proposal);
  broadcastProposal(proposal);
  applyStandingApproval(proposal);
  return proposal;
}

/** A pull request whose change moved after it was approved, proposed by the runtime to merge again (#106). */
function createMerge(session) {
  const patch = (body) => formatPatch({ ...structuredPatch('a/src/lib.rs', 'b/src/lib.rs', 'fn a() {}\n', body, '', '', { context: 3 }), isGit: true });
  const before = patch('fn a() { retry(); }\n');
  const after = patch('fn a() { retry_with_backoff(); }\n');
  const proposal = {
    id: randomUUID(),
    session_id: session.data.id,
    kind: 'github.pr.merge',
    status: 'pending',
    payload: {
      repo: session.data.repo,
      number: 588,
      url: pullUrl(session.data.repo, 588),
      author: 'sloppod[bot]',
      title: 'Retry with backoff',
      body: 'Retries failed calls.',
      base: 'main',
      head: session.data.branch,
      head_sha: sha(),
      reviewed_sha: sha(),
    },
    created_at: now(),
    diff: after,
    commits: [{ sha: sha(), message: 'Fix the build' }],
    // Like the runtime's: each file's part of the two diffs, compared.
    interdiff: formatPatch({ ...structuredPatch('a/src/lib.rs', 'b/src/lib.rs', before.split('@@').slice(1).join('@@'), after.split('@@').slice(1).join('@@'), '', '', { context: 3 }), isGit: true }),
  };
  proposals.set(proposal.id, proposal);
  broadcastProposal(proposal);
  return proposal;
}

function createStack(session) {
  const branch = session.data.branch;
  const layer = (file, before, after, message) => ({
    diff: formatPatch({ ...structuredPatch(`a/${file}`, `b/${file}`, before, after, '', '', { context: 3 }), isGit: true }),
    commits: [{ sha: sha(), message }],
  });
  const proposal = {
    id: randomUUID(),
    session_id: session.data.id,
    kind: 'github.stack.create',
    status: 'pending',
    payload: {
      repo: session.data.repo,
      base: 'main',
      pull_requests: [
        { head: `${branch}-backoff`, base: 'main', head_sha: sha(), title: 'Back off when reconnecting', body: 'The backoff itself.', draft: false },
        { head: `${branch}-ui`, base: `${branch}-backoff`, head_sha: sha(), title: 'Show the reconnect countdown', body: 'Uses the backoff.', draft: false },
      ],
    },
    created_at: now(),
    layers: [
      layer(FILE, 'const DELAY = 1000;\n', 'const MAX_BACKOFF_MS = 10_000;\n', 'Back off exponentially'),
      layer('ui/src/lib/components/Reconnecting.svelte', '<p>Reconnecting…</p>\n', '<p>Reconnecting in {seconds} s…</p>\n', 'Show the countdown'),
    ],
  };
  proposals.set(proposal.id, proposal);
  broadcastProposal(proposal);
  applyStandingApproval(proposal);
  return proposal;
}

function publicProposal(proposal) {
  const { diff: _diff, commits: _commits, layers: _layers, current: _current, interdiff: _interdiff, ...rest } = proposal;
  return rest;
}

/** A one-pixel PNG: what the mock's shown images are. */
const SHOWN_PNG = Buffer.from('iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR4nGP4z8DwHwAFAAH/iZk9HQAAAABJRU5ErkJggg==', 'base64');

/** A valid one-page PDF that says "Hello PDF", for the PDF viewer to render. */
function onePagePdf() {
  const text = 'BT /F1 24 Tf 40 100 Td (Hello PDF) Tj ET';
  const objects = [
    '<< /Type /Catalog /Pages 2 0 R >>',
    '<< /Type /Pages /Kids [3 0 R] /Count 1 >>',
    '<< /Type /Page /Parent 2 0 R /MediaBox [0 0 300 200] /Contents 4 0 R /Resources << /Font << /F1 5 0 R >> >> >>',
    `<< /Length ${text.length} >>\nstream\n${text}\nendstream`,
    '<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>',
  ];
  let pdf = '%PDF-1.4\n';
  const offsets = objects.map((object, i) => {
    const at = pdf.length;
    pdf += `${i + 1} 0 obj\n${object}\nendobj\n`;
    return at;
  });
  const xref = pdf.length;
  pdf += `xref\n0 ${objects.length + 1}\n0000000000 65535 f \n${offsets.map((o) => `${String(o).padStart(10, '0')} 00000 n \n`).join('')}`;
  pdf += `trailer\n<< /Size ${objects.length + 1} /Root 1 0 R >>\nstartxref\n${xref}\n%%EOF\n`;
  return Buffer.from(pdf);
}

/** An ASCII STL of a cube `size` on a side, its twelve triangles, for the 3D viewer. */
function cubeStl(size) {
  const s = size;
  const v = [[0, 0, 0], [s, 0, 0], [s, s, 0], [0, s, 0], [0, 0, s], [s, 0, s], [s, s, s], [0, s, s]];
  const faces = [[0, 2, 1], [0, 3, 2], [4, 5, 6], [4, 6, 7], [0, 1, 5], [0, 5, 4], [1, 2, 6], [1, 6, 5], [2, 3, 7], [2, 7, 6], [3, 0, 4], [3, 4, 7]];
  const facets = faces.map((f) => `facet normal 0 0 0\n outer loop\n${f.map((i) => `  vertex ${v[i].join(' ')}\n`).join('')} endloop\nendfacet\n`);
  return Buffer.from(`solid cube\n${facets.join('')}endsolid cube\n`);
}

/**
 * A shown Markdown document: one line for a name with `short` in it, otherwise a long one with code, a table, links and
 * images of every kind, and raw HTML that mustn't run.
 */
function shownMarkdown(name) {
  if (name.includes('short')) return '# Short note\n\nJust one line.\n';
  const filler = Array.from({ length: 30 }, (_, i) => `Paragraph ${i + 1} of the plan, long enough to wrap.`).join('\n\n');
  return `# The plan

Read the [design](docs/design.md), the [section below](#steps) or [the web](https://example.com/page).

![a diagram](diagram.png) ![a photo](https://example.com/photo.png)

<script>window.parent.postMessage({ sloppodViewerHeight: 9999 }, '*'); document.title = 'ran';</script>
<img src="x" onerror="document.title = 'ran'">

\`\`\`rust
fn main() { println!("hi"); }
\`\`\`

| Step | Who |
| ---- | --- |
| one  | me  |

## Steps

${filler}
`;
}

/** What the mock's shown files hold, by extension: a page whose script says whether it reached the UI, an SVG, or text. */
function shownContent(name) {
  if (name.endsWith('.png')) return { type: 'image/png', bytes: SHOWN_PNG };
  if (name.endsWith('.html')) {
    const page = `<!doctype html><html><body><h1 id="served">${name}</h1><p>Parent: <span id="parent">unknown</span></p>
<script>try { void window.parent.document.body; document.getElementById('parent').textContent = 'reached'; }
catch (e) { document.getElementById('parent').textContent = 'blocked'; }</script></body></html>`;
    return { type: 'text/html', bytes: Buffer.from(page) };
  }
  if (name.endsWith('.svg')) {
    const svg = `<svg xmlns="http://www.w3.org/2000/svg" width="120" height="60"><rect id="shape" width="120" height="60" fill="teal"/></svg>`;
    return { type: 'image/svg+xml', bytes: Buffer.from(svg) };
  }
  if (name.endsWith('.pdf')) return { type: 'application/pdf', bytes: onePagePdf() };
  if (name.endsWith('.stl')) return { type: 'application/octet-stream', bytes: cubeStl(20) };
  if (name.endsWith('.md')) return { type: 'text/markdown', bytes: Buffer.from(shownMarkdown(name)) };
  if (name.endsWith('.log')) return { type: 'text/plain; charset=utf-8', bytes: Buffer.from(`The log of ${name}\nline two\n`) };
  return { type: 'application/octet-stream', bytes: Buffer.from(`The contents of ${name}\n`) };
}

/** The agent's `show_user {port}`: a record per session and port while it isn't retracted. */
function createShownPort(session, port, title) {
  const existing = [...shownPorts.values()].find((p) => p.session_id === session.data.id && p.port === port && !p.retracted_at);
  const record = existing ?? { id: randomUUID(), session_id: session.data.id, port, created_at: now() };
  if (title) record.title = title;
  shownPorts.set(record.id, record);
  return record;
}

/** The agent's `show_user` tool (ADR 34): a record per session and path, with its bytes, as the runtime keeps. */
function createShown(session, path) {
  const name = path.split('/').pop();
  const { type, bytes } = shownContent(name);
  const existing = [...shownFiles.values()].find((f) => f.session_id === session.data.id && f.path === path && !f.retracted_at);
  const file = existing ?? { id: randomUUID(), session_id: session.data.id, path, name, created_at: now() };
  Object.assign(file, {
    size: bytes.length,
    content_type: type,
    read_at: now(),
    kept: true,
    gone: false,
    // As the runtime decides: what the files host shows, rather than sending as an attachment.
    pane: type !== 'application/octet-stream',
  });
  shownFiles.set(file.id, file);
  shownBytes.set(file.id, bytes);
  shownDeleted.delete(file.id);
  return file;
}

/** The agent's `highlight` tool: kept with the session, the session's UIs told, and what it waits on changes. */
function createHighlight(session, text) {
  const highlight = { id: randomUUID(), session_id: session.data.id, text, created_at: now() };
  highlights.set(highlight.id, highlight);
  broadcastHighlight(highlight);
  return highlight;
}

/** Whether a highlight is put off until later (#467): open, with a time still ahead of it. */
const isSnoozed = (highlight) =>
  !highlight.seen_at && !highlight.retracted_at && Boolean(highlight.snoozed_until) && Date.parse(highlight.snoozed_until) > Date.now();

/** Snoozing a highlight again pushes it further out: the timer set for its first time is replaced, not left to fire. */
const wakeTimers = new Map();

/** The user puts a highlight off until later (#467); nothing waits on them until its time, and the runtime brings it
 * back then, pushing it as it does when the agent highlights something. */
function snoozeHighlight(highlight, until) {
  highlight.snoozed_until = until;
  broadcastHighlight(highlight);
  scheduleWake(highlight);
}

function scheduleWake(highlight) {
  clearTimeout(wakeTimers.get(highlight.id));
  const delay = Date.parse(highlight.snoozed_until) - Date.now();
  if (delay > 0) wakeTimers.set(highlight.id, setTimeout(() => wakeHighlight(highlight), delay));
}

/** Its time has passed: it's in the user's list again, as the runtime's periodic check brings it back. */
function wakeHighlight(highlight) {
  wakeTimers.delete(highlight.id);
  if (highlight.seen_at || highlight.retracted_at) return;
  if (!highlight.snoozed_until) return;
  // A timer can fire a moment before its time by the clock: not due yet, it's checked again then, as the runtime's
  // periodic check would.
  if (Date.parse(highlight.snoozed_until) > Date.now()) return scheduleWake(highlight);
  delete highlight.snoozed_until;
  broadcastHighlight(highlight);
}

function broadcastHighlight(highlight) {
  const session = sessions.get(highlight.session_id);
  for (const conn of session?.subscribers ?? []) conn.notify('_sloppod/highlight', { highlight });
  session?.push();
}

function broadcastSecretRequest(request) {
  const session = sessions.get(request.session_id);
  for (const conn of session?.subscribers ?? []) conn.notify('_sloppod/secret_request', { secret_request: request });
  session?.push();
}

function broadcastProposal(proposal) {
  const session = sessions.get(proposal.session_id);
  for (const conn of session?.subscribers ?? []) conn.notify('_sloppod/proposal', { proposal: publicProposal(proposal) });
  // A proposal made or decided changes what the session waits on.
  session?.push();
}

const availableRepos = () => (credentials.some((c) => c.kind === 'github-app') ? REPOS : []);

/** An `owner/name` the user can access, or a bare name that matches exactly one of them. */
/** What a new session can start with besides model access, memory and the repository: the runtime's `starting::offered`. */
// Model access and docs come with every session, so they aren't chosen.
const startingCapabilities = () => ['github', 'packages', 'history', 'subsessions', 'web:read', ...(credentials.some((c) => c.kind === 'chatgpt') ? ['codex'] : [])];
/** Those a session has unless the user leaves them out: codex and sub-sessions only when chosen. */
const onByDefault = () => startingCapabilities().filter((capability) => !['codex', 'subsessions'].includes(capability));
/** A suggestion, as `starting::suggestion` makes it. */
const suggestion = (repo, from = repo ? 'message' : null) => {
  const bot = repo && botOf(repo);
  return { repo, repo_from: from, ...(bot ? { credential: bot.id } : {}), capabilities: onByDefault(), offered: startingCapabilities() };
};

/** The user's bot that reaches a repository on a Forgejo, which a session can get it through without being asked who to act as (ADR 40). */
const botOf = (repo) => credentials.find((c) => c.kind === 'forgejo' && c.config.account === 'bot' && c.config.writable.includes(repo));

/** What the user's bots can push to on their Forgejos: listed, and suggested, beside the App's. */
const botRepos = () => credentials.filter((c) => c.kind === 'forgejo' && c.config.account === 'bot').flatMap((c) => c.config.writable);

/** How long a suggestion takes, so a test can see the pending hint and a later suggestion overtaking an edit. */
const suggestDelay = 60;

/** The message's first line, shortened, as the runtime's `default_title`. */
const defaultTitle = (prompt) => prompt.trim().split('\n')[0].slice(0, 60).trim();

function deriveRepo(prompt, also = []) {
  const repos = [...availableRepos(), ...botRepos(), ...also.filter((repo) => !availableRepos().some((r) => r.toLowerCase() === repo.toLowerCase()))];
  const full = repos.find((repo) => prompt.includes(repo));
  if (full) return full;
  const bare = repos.filter((repo) => new RegExp(`\\b${repo.split('/').at(-1)}\\b`, 'i').test(prompt));
  return bare.length === 1 ? bare[0] : null;
}

/** Creates a session from its first message, which is recorded right away and queued for the agent; `parent` makes it a
 * sub-session. */
/** A new session's model, as the runtime picks it: a sub-session's from the setting for sub-sessions, Sonnet unless set. */
function modelOf(parent) {
  if (!parent) return settings.model ? { model: settings.model } : {};
  const model = settings.sub_session_model === 'parent' ? sessions.get(parent)?.data.model : (settings.sub_session_model ?? 'sonnet');
  return model ? { model } : {};
}

function createSession({ prompt, repo, title, capabilities, parent, starting, images = [], uploads = [] }) {
  const id = starting?.id ?? randomUUID();
  const created = now();
  // Absent, the repository is derived from the prompt; null means none. A starting set given as grants has its own.
  const sessionRepo = starting ? starting.repo : repo === undefined ? deriveRepo(prompt) : repo;
  const branch = sessionRepo ? `sloppod/${id.slice(0, 8)}` : null;
  // Like the runtime: the chosen capabilities, and GitHub too when there's a repository, which needs it.
  const chosen = (capability) => (capabilities ?? ['github', 'packages', 'history', 'web:read']).includes(capability) || (capability === 'github' && sessionRepo);
  const session = new MockSession({
    id,
    title: title ?? (defaultTitle(prompt) || images[0]?.uri || uploaded.get(uploads[0])?.upload.name || 'Image'),
    repo: sessionRepo,
    branch,
    grants: [
      ...(starting
        ? starting.grants
        : [
            newGrant('model', {}, grantable.model),
            newGrant('docs', {}, grantable.docs),
            ...['github', 'packages', 'history', 'subsessions', 'web:read', 'codex'].filter(chosen).map((capability) => newGrant(capability, {}, grantable[capability])),
          ]),
      ...(sessionRepo && !starting
        ? [
            newGrant(
              'repo',
              { repo: sessionRepo, access: 'rw', branch },
              `${sessionRepo}: read, and push the session branch \`${branch}\` and branches named after it.`,
            ),
          ]
        : []),
      newGrant(
        'memory',
        { namespace: sessionRepo ?? 'bo0tzz', access: 'rw' },
        `Long-term memory (memini), in the namespace ${sessionRepo ?? 'bo0tzz'}.`,
      ),
    ],
    phase: 'starting',
    agent: 'claude-code',
    kind: 'work',
    review: settings.review,
    ...modelOf(parent),
    created_at: created,
    updated_at: created,
    active_at: created,
    ...(parent ? { parent_id: parent } : {}),
  });
  sessions.set(id, session);
  for (const grant of session.data.grants) if (grant.capability === 'repo') tagSessionRepo(session, grant.params.repo);
  // Like the runtime: the files uploaded for it become the session's, linked after its text and images.
  for (const upload of uploads) uploaded.get(upload).session = id;
  const blocks = [
    ...images.map((image) => ({ type: 'image', ...image })),
    ...uploads.map((upload) => uploadLink(uploaded.get(upload).upload)),
  ];
  queuePrompt(session, prompt, undefined, undefined, undefined, blocks);
  return session;
}

/** Messages queued behind the running turn, `{ id, text, resolve, reject }`; UIs show them and can steer them in. */
const waitingList = (session) => (session.waiting ??= []);

/** What a waiting message holds: its text, unless a test queued more. */
const waitingPrompt = ({ text, prompt }) => prompt ?? [{ type: 'text', text }];

/** Steers the agent hasn't taken yet, `{ id, text, deliver }`, while a test holds them (`/_mock/hold-steers`). */
const steeringList = (session) => (session.steering ??= []);

function broadcastQueue(session, conns = session.subscribers) {
  const messages = waitingList(session).map((message) => ({ id: message.id, prompt: waitingPrompt(message) }));
  const steering = steeringList(session).map((message) => ({ id: message.id, prompt: waitingPrompt(message) }));
  for (const conn of conns ?? []) conn.notify('_sloppod/queue', { sessionId: session.data.id, messages, steering });
  session.push();
}

/** Like the runtime, runs the next queued message once a turn ends. */
function startWaiting(session) {
  const next = waitingList(session).shift();
  if (!next) return;
  broadcastQueue(session);
  runTurn(session, next.text, { messageId: next.id, images: promptExtras(next.prompt ?? []) }).then(next.resolve, next.reject);
}

function queuePrompt(session, text, done = () => {}, fail = () => {}, messageId = undefined, images = []) {
  echoUser(session, text, { messageId, images });
  session.queue.push({ text, done, fail });
}

/** Brings the agent up after `ms`, then runs everything queued so far as one turn. */
function startAgent(session, ms) {
  if (session.startTimer) return;
  session.startTimer = setTimeout(() => {
    session.startTimer = null;
    if (!sessions.has(session.data.id)) return;
    rememberModels();
    delete session.data.agent_status;
    delete session.data.agent_error;
    // What its supervisor says of its volume once it's up (#455): 700 MB of 20 GB.
    session.data.disk ??= { used: 700_000_000, size: 20_000_000_000, seen_at: now() };
    session.setPhase('idle');
    const items = session.queue.splice(0);
    if (items.length === 0) return;
    runTurn(
      session,
      items.map((item) => item.text).join('\n\n'),
      { echo: false },
    ).then(
      (stopReason) => items.forEach((item) => item.done(stopReason)),
      (error) => items.forEach((item) => item.fail(error)),
    );
  }, ms);
}

/** The user's endpoints' models (#461), as the runtime adds them to the models offered: `endpoint:<id>:<model>`. */
const endpointModels = () =>
  credentials
    .filter((c) => c.kind === 'endpoint')
    .flatMap((c) => c.config.models.map((model) => ({ value: `endpoint:${c.id}:${model}`, name: `${model} (${c.name})` })));

/** The runtime remembers the models the agent offered, for the settings page. */
const rememberModels = () => (settings.models = MODELS.map(({ value, name }) => ({ value, name })));

/** Like a pod whose first start fails: a status, then the error, then a start that works. */
function failStart(session) {
  session.data.agent_status = 'cloning https://github.com/bo0tzz/sloppod.git';
  setTimeout(() => {
    const error = 'preparing the pod: git clone exited with status 128';
    delete session.data.agent_status;
    session.data.agent_error = error;
    session.emit({ sessionUpdate: 'notice', severity: 'error', title: "The session's pod couldn't start the agent", description: error });
    session.broadcast();
  }, 2500);
}

/** Like a pod whose repository's tools the tool store refused as it was prepared, before the agent is up. */
function refuseTools(session) {
  const problem = "the tool store refused some of the repository's tools, so the session starts without them: node@22: not locked (no checksum)";
  session.data.agent_status = problem;
  session.data.tools_problem = problem;
}

/** Like a pod the cluster can't place for a while for lack of memory (#454). */
function waitForRoom(session) {
  session.data.unschedulable = 'waiting for room (insufficient memory)';
  session.broadcast();
  setTimeout(() => {
    delete session.data.unschedulable;
    session.broadcast();
  }, 1500);
}

// A failing start shows its cloning for long enough to be seen on a slow runner, and its retry after that.
const startupDelay = (prompt) =>
  /failing start/i.test(prompt) ? 6000 : /slow start|no room/i.test(prompt) ? 3000 : DELAY * 8;

function cancelTurn(session) {
  if (session.turn) session.turn.cancelled = true;
  for (const pending of [...session.pending.values()]) {
    if (pending.blocking) resolvePending(session, pending, pending.cancelled);
  }
}

// --- ACP over WebSocket ---------------------------------------------------------------------

function handleCall(conn, message) {
  const { id, method, params = {} } = message;
  const session = params.sessionId ? sessions.get(params.sessionId) : undefined;
  const needLoaded = () => {
    if (!session || !conn.loaded.has(session.data.id)) {
      if (id !== undefined) conn.error(id, -32602, 'Session not loaded');
      return false;
    }
    return true;
  };

  /** Takes a message out of the queue behind the running turn, answering with an error if it isn't there. */
  const takeWaiting = () => {
    const waiting = waitingList(session);
    const index = waiting.findIndex((message) => message.id === params.id);
    if (index < 0) {
      conn.error(id, -32002, "that message isn't queued any more");
      return undefined;
    }
    const [message] = waiting.splice(index, 1);
    broadcastQueue(session);
    return message;
  };

  switch (method) {
    case 'initialize':
      conn.respond(id, {
        protocolVersion: 1,
        agentCapabilities: { loadSession: true, promptCapabilities: { image: true, audio: false, embeddedContext: false } },
        agentInfo: { name: 'sloppod-mock', version: '0.0.0' },
        authMethods: [],
        _meta: { steering: { supported: true } },
      });
      return;

    case 'session/load': {
      if (!session) {
        conn.error(id, -32602, `Unknown session ${params.sessionId}`);
        return;
      }
      // With `/_mock/fail-loads?for=<ms>`, loads fail that long, the connection itself being fine.
      if (Date.now() < failLoadsUntil) {
        conn.error(id, -32603, 'the runtime could not read the session');
        return;
      }
      // With `/_mock/drop?slowload=<ms>`, loads are answered that long after they come.
      if (Date.now() < slowLoadsUntil) {
        setTimeout(() => handleCall(conn, message), slowLoadsUntil - Date.now());
        return;
      }
      if (proposeOnLoad && !proposeOnLoad.used) {
        // The proposal falls after the UI's REST fetch of proposals and before this connection subscribes (#423).
        const hook = proposeOnLoad;
        hook.used = true;
        void Promise.race([hook.fetched, new Promise((resolve) => setTimeout(resolve, 5000))]).then(() => {
          createProposal(session);
          proposeOnLoad = null;
          handleCall(conn, message);
        });
        return;
      }
      // Like the runtime: only the latest of the log, with where to ask for older pages — by sequence number, which is
      // one sequence across every session. A UI that says how far its own copy reaches (`_meta.sloppod.after`) is sent
      // only what came after that instead, when the log still holds the point and what follows fits in a page (#449).
      const after = params._meta?.sloppod?.after;
      const point = typeof after === 'number' ? session.log.findIndex((entry) => entry._meta.sloppod.seq === after) : -1;
      const resumed = point !== -1 && session.log.length - point - 1 <= historyPage;
      const start = resumed ? point + 1 : Math.max(0, session.log.length - historyPage);
      for (const entry of session.log.slice(start)) conn.notify('session/update', entry);
      // Every load as it happens, so a test can see what a reconnect was sent (`/_mock/loads`).
      loads.push({ session: session.data.id, after: after ?? null, resumed, updates: session.log.length - start });
      session.subscribers.add(conn);
      conn.loaded.add(session.data.id);
      // Like the runtime: the queue before the response.
      broadcastQueue(session, [conn]);
      conn.respond(id, {
        configOptions: session.configOptions(),
        // A resumed one has no boundary of its own to give: the UI's own still holds.
        _meta: {
          sloppod: resumed ? { resumed: true } : { resumed: false, historyBefore: start > 0 ? session.log[start]._meta.sloppod.seq : null },
        },
      });
      for (const pending of session.pending.values()) sendPending(session, pending, conn);
      return;
    }

    case '_sloppod/history': {
      if (!needLoaded()) return;
      if (failHistory) {
        failHistory = false;
        conn.error(id, -32000, 'the session log could not be read');
        return;
      }
      // Held, the reader waiting on it; released, this call is handled then, as the runtime would have answered it.
      if (holdHistory && !holdHistory.taken) {
        const { held } = holdHistory;
        holdHistory.taken = true;
        held.then(() => handleCall(conn, message));
        return;
      }
      // `before` is a sequence number, as the runtime's is: the page is the log before the first entry at or after it.
      const first = session.log.findIndex((entry) => entry._meta.sloppod.seq >= Number(params.before));
      const end = first === -1 ? session.log.length : first;
      const start = Math.max(0, end - historyPage);
      const page = session.log.slice(start, end);
      conn.respond(id, {
        updates: page.map((entry) => entry.update),
        at: page.map((entry) => entry._meta.sloppod.at),
        seqs: page.map((entry) => entry._meta.sloppod.seq),
        before: start > 0 ? session.log[start]._meta.sloppod.seq : null,
      });
      return;
    }

    case 'session/prompt': {
      if (!needLoaded()) return;
      const messageId = params._meta?.sloppod?.messageId ?? randomUUID();
      // Like the runtime: a message taken back out of the queue doesn't run when it's sent again.
      if (session.removed?.has(messageId)) {
        conn.respond(id, { stopReason: 'cancelled' });
        return;
      }
      // Like the runtime: a message sent again isn't run twice.
      const received = session.log.some(
        (entry) => entry.update.sessionUpdate === 'user_message_chunk' && entry.update.messageId === messageId,
      );
      if (received || waitingList(session).some((waiting) => waiting.id === messageId)) {
        conn.respond(id, { stopReason: 'end_turn', _meta: { sloppod: { alreadyReceived: true } } });
        return;
      }
      // Tests drop the connection as a prompt arrives, before or after the runtime takes it.
      const drop = dropNextPrompt;
      dropNextPrompt = null;
      if (drop === 'before') {
        conn.ws.terminate();
        return;
      }
      // Dropped as soon as the prompt is taken, so this connection never hears about it, e.g. its queue entry.
      if (drop === 'after') conn.ws.terminate();
      if (failNextPrompt && drop === null) {
        failNextPrompt = false;
        conn.error(id, -32000, 'the runtime refused it');
        return;
      }
      let prompt;
      try {
        prompt = resolveUploads(session.data.id, params.prompt ?? []);
      } catch (error) {
        conn.error(id, -32602, error.message);
        return;
      }
      const extras = promptExtras(prompt);
      // A model picked that needs the agent started again is moved onto first (#461).
      if (session.data.pending_model) {
        session.data.model = session.data.pending_model;
        if (!session.data.model.startsWith('endpoint:')) session.model = session.data.model;
        delete session.data.pending_model;
        session.broadcast();
      }
      if (session.data.phase === 'parked') session.setPhase('starting');
      if (session.data.phase === 'starting' || session.data.phase === 'disconnected') {
        queuePrompt(
          session,
          promptText(params.prompt),
          (stopReason) => conn.respond(id, { stopReason }),
          (error) => conn.error(id, -32603, String(error)),
          messageId,
          extras,
        );
        startAgent(session, DELAY * 8);
        return;
      }
      if (session.turn) {
        waitingList(session).push({
          id: messageId,
          text: promptText(params.prompt),
          ...(extras.length ? { prompt } : {}),
          resolve: (stopReason) => conn.respond(id, { stopReason }),
          reject: (error) => conn.error(id, -32603, String(error)),
        });
        broadcastQueue(session);
        return;
      }
      if (session.data.phase !== 'idle') {
        conn.error(id, -32000, `The session is ${session.data.phase}`);
        return;
      }
      runTurn(session, promptText(params.prompt), { messageId, images: extras }).then(
        (stopReason) => conn.respond(id, { stopReason }),
        (error) => 
          error === LINK_DROPPED
            ? conn.error(id, -32006, "the agent's link dropped; the message is kept, and runs once the agent is back if it didn't get it")
            : conn.error(id, -32603, String(error)),
      );
      return;
    }

    // The UI moved on to another session: nothing more of this one goes to the connection.
    case 'session/close':
      if (session) {
        session.subscribers.delete(conn);
        conn.loaded.delete(session.data.id);
        for (const pending of session.pending.values()) pending.requests.delete(conn);
      }
      conn.respond(id, {});
      return;

    case 'session/cancel':
      if (session) cancelTurn(session);
      return;

    // Like the runtime (#47): only the latest message of the user's own, with nothing but the agent's output after it
    // and nothing waiting; a running turn is stopped first, then the edit runs marked as one.
    case '_sloppod/edit_message': {
      if (!needLoaded()) return;
      const messageId = params._meta?.sloppod?.messageId ?? randomUUID();
      const latest = session.log.findLast((entry) => entry.update.sessionUpdate === 'user_message_chunk')?.update;
      const own = latest && !latest._meta?.sloppod?.steering && !latest._meta?.sloppod?.notice;
      if (!own || latest.messageId !== params.messageId || waitingList(session).length > 0) {
        conn.error(id, -32004, "only your latest message can be edited, and only while nothing but the agent's reply came after it");
        return;
      }
      const run = () =>
        runTurn(session, promptText(params.prompt), { messageId, edits: params.messageId }).then(
          (stopReason) => conn.respond(id, { stopReason }),
          (error) => conn.error(id, -32603, String(error)),
        );
      if (!session.turn) {
        run();
        return;
      }
      cancelTurn(session);
      const waitForStop = setInterval(() => {
        if (session.turn) return;
        clearInterval(waitForStop);
        run();
      }, 10);
      return;
    }

    case '_sloppod/remove_queued': {
      if (!needLoaded()) return;
      const message = takeWaiting();
      if (!message) return;
      (session.removed ??= new Set()).add(message.id);
      // Tests drop the connection before either answer reaches the UI.
      if (dropNextRemove) {
        dropNextRemove = false;
        conn.ws.terminate();
      }
      conn.respond(id, { prompt: waitingPrompt(message) });
      message.resolve('cancelled');
      return;
    }

    case '_sloppod/steer_queued': {
      if (!needLoaded()) return;
      const message = takeWaiting();
      if (!message) return;
      if (session.turn) {
        const deliver = () => {
          echoUser(session, message.text, { steering: true, messageId: message.id, images: promptExtras(message.prompt ?? []) });
          session.turn?.steers.push({ text: message.text });
          conn.respond(id, { outcome: 'injected' });
          message.resolve('end_turn');
        };
        // Like an agent too busy to take it: on its way, shown as steered in, until the test lets it through.
        if (session.holdSteers) {
          steeringList(session).push({ id: message.id, text: message.text, prompt: message.prompt, deliver });
          broadcastQueue(session);
          return;
        }
        deliver();
      } else {
        runTurn(session, message.text, { images: promptExtras(message.prompt ?? []) }).then(message.resolve, message.reject);
        conn.respond(id, { outcome: 'startedNewTurn' });
      }
      return;
    }

    case '_session/steering': {
      if (!needLoaded()) return;
      const text = promptText(params.prompt);
      if (session.data.phase === 'starting' || session.data.phase === 'disconnected') {
        queuePrompt(session, text);
        startAgent(session, DELAY * 8);
        conn.respond(id, { outcome: 'queued' });
        return;
      }
      if (!session.turn) {
        if (session.data.phase !== 'idle') {
          conn.error(id, -32000, `The session is ${session.data.phase}`);
          return;
        }
        void runTurn(session, text);
        conn.respond(id, { outcome: 'startedNewTurn' });
        return;
      }
      echoUser(session, text, { steering: true });
      session.turn.steers.push({ text });
      conn.respond(id, { outcome: 'injected' });
      return;
    }

    case 'session/set_config_option': {
      if (!needLoaded()) return;
      // To or from an endpoint's model, the runtime moves the session itself, at its next message (#461).
      const onEndpoint = (value) => typeof value === 'string' && value.startsWith('endpoint:');
      if (params.configId === 'model' && (onEndpoint(params.value) || onEndpoint(session.data.model))) {
        if (onEndpoint(params.value) && !endpointModels().some((model) => model.value === params.value)) {
          conn.error(id, -32602, 'that endpoint isn\'t one of yours any more');
          return;
        }
        // It applies at the next message; picking the current model again takes it back.
        if (params.value === session.data.model) delete session.data.pending_model;
        else session.data.pending_model = params.value;
        session.broadcast();
        conn.respond(id, {});
        return;
      }
      if (params.configId !== 'model' || !MODELS.some((model) => model.value === params.value)) {
        conn.error(id, -32602, `Invalid value ${params.value} for ${params.configId}`);
        return;
      }
      session.model = params.value;
      const configOptions = session.configOptions();
      // Other viewers hear about it the way the adapter reports it; the load response carries the state.
      for (const other of session.subscribers) {
        if (other !== conn) {
          other.notify('session/update', {
            sessionId: session.data.id,
            update: { sessionUpdate: 'config_option_update', configOptions },
          });
        }
      }
      conn.respond(id, { configOptions });
      return;
    }

    default:
      if (id !== undefined) conn.error(id, -32601, `Method not found: ${method}`);
  }
}

// --- REST -----------------------------------------------------------------------------------

// Errors as the runtime answers them (docs/api.md): the handlers give `{error: message}`, and the code follows from the status.
const ERROR_CODES = { 400: 'invalid', 401: 'unauthenticated', 403: 'forbidden', 404: 'not_found', 409: 'conflict', 502: 'upstream', 503: 'unavailable' };

function json(res, status, body) {
  if (status >= 400 && typeof body?.error === 'string') {
    body = { error: { code: ERROR_CODES[status] ?? (status >= 500 ? 'internal' : 'invalid'), message: body.error } };
  }
  res.writeHead(status, { 'content-type': 'application/json' });
  res.end(body === undefined ? '' : JSON.stringify(body));
}

async function readBody(req) {
  let data = '';
  for await (const chunk of req) data += chunk;
  if (!data) return {};
  return JSON.parse(data);
}

/** Files uploaded for messages to link to, by id: `{ upload, session }`, `session` null until a new session takes it. */
const uploaded = new Map();
const MAX_UPLOAD_BYTES = 25 << 20;
const MAX_UPLOADS_PER_MESSAGE = 10;
/** Set by `/_mock/fail-next-upload`: the next upload fails. */
let failNextUpload = false;

/** Like the runtime: takes a file's bytes, refusing one over the cap as soon as the body passes it. */
async function upload(req, res, url, session) {
  const name = url.searchParams.get('name');
  if (!name) return json(res, 400, { error: { code: 'invalid', message: 'a file needs a name' } });
  if (failNextUpload) {
    failNextUpload = false;
    for await (const _ of req);
    return json(res, 502, { error: { code: 'unavailable', message: 'the upload was cut off' } });
  }
  let size = 0;
  for await (const chunk of req) {
    size += chunk.length;
    if (size > MAX_UPLOAD_BYTES) {
      res.setHeader('connection', 'close');
      return json(res, 413, { error: { code: 'invalid', message: 'a file can be at most 25 MB' } });
    }
  }
  const id = randomUUID();
  const safe = name.replace(/[^A-Za-z0-9._-]/g, '_').replace(/^\.+/, '').slice(0, 100) || 'file';
  const file = {
    id,
    name,
    path: `/workspace/home/uploads/${id}/${safe}`,
    mimeType: req.headers['content-type'] || 'application/octet-stream',
    size,
  };
  uploaded.set(id, { upload: file, session });
  return json(res, 201, file);
}

const uploadLink = (file) => ({
  type: 'resource_link',
  uri: `file://${file.path}`,
  name: file.name,
  mimeType: file.mimeType,
  size: file.size,
  _meta: { sloppod: { upload: file.id } },
});

/** Like the runtime: a prompt's links to uploaded files become links to where each is in the pod, whatever else they
 * said. Throws for more than ten, or an id that isn't a file uploaded to `session`. */
function resolveUploads(session, prompt) {
  const linking = (block) => block?.type === 'resource_link' && block._meta?.sloppod?.upload !== undefined;
  if (prompt.filter(linking).length > MAX_UPLOADS_PER_MESSAGE) {
    throw new Error(`a message links to at most ${MAX_UPLOADS_PER_MESSAGE} files`);
  }
  return prompt.map((block) => {
    if (!linking(block)) return block;
    const id = block._meta.sloppod.upload;
    const kept = uploaded.get(id);
    if (!kept || kept.session !== session) throw new Error(`${id} isn't a file uploaded to this session`);
    return uploadLink(kept.upload);
  });
}

/** What a prompt carries besides its text: its images and links, echoed after the text. */
const promptExtras = (prompt) => prompt.filter((block) => block?.type === 'image' || block?.type === 'resource_link');

const sortedSessions = () =>
  [...sessions.values()]
    .map((s) => s.data)
    .filter((d) => d.kind === 'work' && !d.deleted_at)
    .sort((a, b) => Date.parse(b.active_at) - Date.parse(a.active_at));

async function handleApi(req, res, url) {
  const parts = url.pathname.replace(/^\/api\/v1\/?/, '').split('/').filter(Boolean);
  const method = req.method;

  if (parts[0] === 'uploads' && parts.length === 1 && method === 'POST') return upload(req, res, url, null);
  if (parts[0] === 'sessions' && parts[2] === 'uploads' && parts.length === 3 && method === 'POST') {
    const session = sessions.get(parts[1]);
    if (!session || session.data.deleted_at) return json(res, 404, { error: 'not found' });
    return upload(req, res, url, session.data.id);
  }

  if (parts[0] === 'repos' && parts.length === 1 && method === 'GET') return json(res, 200, [...availableRepos(), ...botRepos()]);
  if (parts[0] === 'me' && parts.length === 1 && method === 'GET') {
    return json(res, 200, { user: req.headers['x-forwarded-user'] ?? 'bo0tzz', ...runtimeBuild, previews: !previewsOff });
  }

  if (parts[0] === 'me' && parts[1] === 'seen' && parts.length === 2 && method === 'POST') {
    // A visit ends once the user has been away for half an hour (#137).
    if (visit.seen_at && Date.now() - Date.parse(visit.seen_at) > VISIT_GAP_MS) visit.last_visit = visit.seen_at;
    visit.seen_at = now();
    return json(res, 200, { last_visit: visit.last_visit });
  }
  if (parts[0] === 'dashboard' && parts.length === 1 && method === 'GET') {
    const since = url.searchParams.get('since');
    const runId = url.searchParams.get('run');
    if (since && Number.isNaN(Date.parse(since))) return json(res, 400, { error: "since isn't an RFC 3339 time" });
    if (since && runId) return json(res, 400, { error: 'give since or run, not both' });
    if (runId && !autopilotRun(runId)) return json(res, 404, { error: 'not found' });
    return json(res, 200, dashboard(since ?? undefined, runId ?? undefined));
  }

  // A link to a .png is a 1×1 image; one with "missing" in it fails; anything else isn't an image (#282).
  if (parts[0] === 'image-link' && parts.length === 1 && method === 'POST') {
    const { url: link } = await readBody(req);
    if (link.includes('missing')) return json(res, 502, { error: 'the server answered 404 Not Found' });
    if (!link.endsWith('.png')) return json(res, 400, { error: "it's text/html, not an image" });
    res.writeHead(200, { 'content-type': 'image/png' });
    return res.end(Buffer.from('iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR4nGP4z8DwHwAFAAH/iZk9HQAAAABJRU5ErkJggg==', 'base64'));
  }
  if (parts[0] === 'credentials') return handleCredentials(req, res, parts);
  if (parts[0] === 'capabilities') return handleCapabilities(req, res, parts);
  if (parts[0] === 'work') return handleWork(req, res, parts, { json, readBody, user: req.headers['x-forwarded-user'] ?? 'bo0tzz', accounts: () => ({ credentials, quotas }) });
  if (parts[0] === 'quotas' && parts.length === 1 && method === 'GET') return json(res, 200, quotas);
  if (parts[0] === 'autopilot' && parts[1] === 'suggestions' && method === 'GET') {
    return json(res, 200, { ...suggested, suggestions: suggested.suggestions.filter((s) => !autopilotGoing(s.account)) });
  }
  if (parts[0] === 'spend' && parts.length === 1 && method === 'GET') return json(res, 200, spend);
  if (parts[0] === 'standing-approvals') return handleStandingApprovals(req, res, parts);
  if (parts[0] === 'handlers') {
    if (parts.length === 1 && method === 'GET') return json(res, 200, [...BUILTIN_HANDLERS, ...ownerHandlers]);
    if (parts.length === 1 && method === 'POST') {
      const body = await readBody(req);
      if (!String(body.template ?? '').includes('{url}')) {
        return json(res, 400, { error: { code: 'invalid', message: "the URL needs `{url}` where the file's link goes" } });
      }
      const handler = {
        id: randomUUID(),
        name: String(body.name).trim(),
        accepts: body.accepts.map((a) => String(a).replace(/^\./, '').toLowerCase()),
        template: String(body.template).trim(),
        ...(body.hint ? { hint: body.hint } : {}),
        views: body.views ?? 1,
      };
      ownerHandlers.push(handler);
      return json(res, 201, handler);
    }
    if (parts.length === 2 && method === 'DELETE') {
      const at = ownerHandlers.findIndex((h) => h.id === parts[1]);
      if (at < 0) return json(res, 404, { error: { code: 'not_found', message: 'no such handler' } });
      ownerHandlers.splice(at, 1);
      res.writeHead(204);
      return res.end();
    }
  }
  if (parts[0] === 'publications') {
    if (parts.length === 1 && method === 'GET') {
      const list = [...publications.values()].sort((a, b) => b.created_at.localeCompare(a.created_at));
      return json(res, 200, list.map((p) => publicPublication(p.revoked_at ? { ...p, url: '' } : p)));
    }
    if (parts.length === 3 && parts[1] === 'snapshots' && method === 'GET') {
      const snapshot = snapshots.get(parts[2]);
      if (!snapshot) return json(res, 404, { error: { code: 'not_found', message: 'no such snapshot' } });
      res.writeHead(200, {
        'content-type': snapshot.type,
        'x-content-type-options': 'nosniff',
        'content-security-policy': "default-src 'none'; img-src data:; style-src 'unsafe-inline'; sandbox",
      });
      return res.end(snapshot.bytes);
    }
    if (parts.length >= 5 && parts[1] === 'snapshots' && parts[3] === 'files' && method === 'GET') {
      const path = parts.slice(4).map(decodeURIComponent).join('/');
      const file = snapshots.get(parts[2])?.files?.[path];
      if (!file) return json(res, 404, { error: { code: 'not_found', message: 'no such file' } });
      res.writeHead(200, {
        'content-type': 'application/octet-stream',
        'content-disposition': `attachment; filename="${path.split('/').pop()}"`,
        'x-content-type-options': 'nosniff',
      });
      return res.end(file.bytes);
    }
    if (parts.length === 2 && method === 'DELETE') {
      const publication = publications.get(parts[1]);
      if (!publication) return json(res, 404, { error: { code: 'not_found', message: 'no such publication' } });
      publication.revoked_at ??= now();
      res.writeHead(204);
      return res.end();
    }
  }
  if (parts[0] === 'kube' && parts.length === 1 && method === 'GET') return json(res, 200, KUBE);
  if (parts[0] === 'namespace' && parts.length === 1 && method === 'GET') return json(res, 200, NAMESPACE);
  if (parts[0] === 'kube' && parts[1] === 'check' && method === 'POST') {
    const { params: _, ...checked } = checkKube(await readBody(req));
    return checked.error ? json(res, 400, { error: checked.error }) : json(res, 200, checked);
  }
  if (parts[0] === 'hosts') {
    if (parts.length === 1 && method === 'GET') return json(res, 200, { packages: PACKAGE_HOSTS, own: ownerHosts });
    if (parts.length === 1 && method === 'POST') {
      const host = String((await readBody(req)).host ?? '').trim().toLowerCase();
      if (!/^[a-z0-9-]+(\.[a-z0-9-]+)+$/.test(host)) return json(res, 400, { error: `${JSON.stringify(host)} isn't a host's name` });
      if (ownerHosts.some((h) => h.host === host)) return json(res, 409, { error: `your sessions reach ${host} already` });
      ownerHosts.push({ host, proposal_id: null, added_at: now() });
      ownerHosts.sort((a, b) => a.host.localeCompare(b.host));
      return json(res, 201, ownerHosts);
    }
    if (parts.length === 2 && method === 'DELETE') {
      const index = ownerHosts.findIndex((h) => h.host === decodeURIComponent(parts[1]));
      if (index < 0) return json(res, 404, { error: 'not found' });
      ownerHosts.splice(index, 1);
      res.writeHead(204).end();
      return;
    }
  }
  if (parts[0] === 'tags') return handleTags(req, res, parts, { json, readBody, sessions });
  if (parts[0] === 'presets') return handlePresets(req, res, parts, { json, readBody });
  if (parts[0] === 'skills') return handleSkills(req, res, parts, { json, readBody });
  if (parts[0] === 'boards') return handleBoards(req, res, parts, { json, sessions });

  if (parts[0] === 'storage' && parts.length === 1 && method === 'GET') {
    // Every session has a volume, of 20 GB, deleted ones too; and one whose session nobody knows.
    const volumes = [...sessions.values()].map((session) => ({
      name: `workdir-sloppod-${session.data.id}`,
      capacity: 20_000_000_000,
      session: session.data,
    }));
    volumes.push({ name: 'workdir-sloppod-00000000-0000-7000-8000-000000000000', capacity: 20_000_000_000 });
    return json(res, 200, { volumes });
  }

  if (parts[0] === 'settings' && parts.length === 1) {
    if (method === 'GET') return json(res, 200, { ...settings, models: [...settings.models, ...endpointModels()], agent_models: settings.models.length > 0 ? { 'claude-code': settings.models } : {} });
    if (method === 'PUT') {
      const body = await readBody(req);
      // A settings change the mock was asked to make slow, once (#370).
      if (settingsDelay > 0) {
        await new Promise((resolve) => setTimeout(resolve, settingsDelay));
        settingsDelay = 0;
      }
      if ('model' in body) {
        if (body.model !== null && typeof body.model !== 'string') return json(res, 400, { error: 'model must be a string or null' });
        settings.model = body.model || null;
      }
      if ('sub_session_model' in body) {
        if (body.sub_session_model !== null && typeof body.sub_session_model !== 'string') {
          return json(res, 400, { error: 'sub_session_model must be a string or null' });
        }
        settings.sub_session_model = body.sub_session_model || null;
      }
      if ('session_budget' in body) {
        const budget = body.session_budget;
        if (budget !== null && !(typeof budget === 'number' && Number.isFinite(budget) && budget > 0)) {
          return json(res, 400, { error: 'session_budget is a number of dollars above 0, or null' });
        }
        settings.session_budget = budget;
      }
      if ('instructions' in body) {
        if (body.instructions !== null && typeof body.instructions !== 'string') {
          return json(res, 400, { error: 'instructions must be a string or null' });
        }
        settings.instructions = body.instructions?.trim() || null;
      }
      if ('review' in body) {
        if (!['off', 'required'].includes(body.review)) return json(res, 400, { error: 'review must be one of off, required' });
        settings.review = body.review;
      }
      if ('timezone' in body) {
        if (body.timezone !== 'UTC' && !Intl.supportedValuesOf('timeZone').includes(body.timezone)) {
          return json(res, 400, { error: `${body.timezone} isn't a timezone, e.g. Europe/Amsterdam` });
        }
        settings.timezone = body.timezone;
      }
      for (const [field, most] of [
        ['autopilot_suggest_hours', 168],
      ]) {
        if (!(field in body)) continue;
        const value = body[field];
        if (!(typeof value === 'number' && value >= 0 && value <= most)) return json(res, 400, { error: `${field} is 0 to ${most}` });
        settings[field] = value;
      }
      return json(res, 200, settings);
    }
  }

  if (parts[0] === 'sessions') {
    if (parts.length === 1 && method === 'GET') return json(res, 200, sortedSessions());
    if (parts.length === 2 && parts[1] === 'suggest' && method === 'POST') {
      const body = await readBody(req);
      const prompt = typeof body.prompt === 'string' ? body.prompt : '';
      let fromItem = null;
      let configured = null;
      if (body.work_item) {
        const item = workItem(body.work_item);
        if (!item) return json(res, 400, { error: "that isn't one of your work items" });
        // As `starting::with_item`: the item's title, description and the repositories it links.
        const linked = item.links.filter((l) => l.kind === 'issue' || l.kind === 'pull_request').map((l) => l.target.split('#')[0]);
        // As `starting::by_token`: the graph's autopilot settings' grants of its repositories with a token.
        const byToken = autopilotGrants(item.graph_id).filter(
          (g) => g.capability === 'repo' && credentials.some((c) => c.id === g.credential && isRepoToken(c) && tokenReaches(c, g.params?.repo)) && linked.some((repo) => repo.toLowerCase() === String(g.params?.repo).toLowerCase()),
        );
        const text = [`The work item: ${item.title}`, item.description, ...linked.map((repo) => `Repository: ${repo}`)].join('\n');
        fromItem = deriveRepo(text) ?? deriveRepo(text, byToken.map((g) => g.params.repo));
        configured = byToken.find((g) => g.params.repo.toLowerCase() === fromItem?.toLowerCase());
      }
      await sleep(suggestDelay);
      const named = deriveRepo(prompt);
      if (named) return json(res, 200, suggestion(named, 'message'));
      const set = suggestion(fromItem, fromItem ? 'work_item' : null);
      if (configured) Object.assign(set, { credential: configured.credential }, configured.params.branches === 'named' ? { branches: 'named' } : {});
      return json(res, 200, set);
    }
    if (parts.length === 1 && method === 'POST') {
      const body = await readBody(req);
      if (typeof body.prompt !== 'string' || (!body.prompt.trim() && !body.images?.length && !body.uploads?.length)) {
        return json(res, 400, { error: 'prompt is required' });
      }
      const uploads = body.uploads ?? [];
      if (uploads.length > MAX_UPLOADS_PER_MESSAGE) {
        return json(res, 400, { error: `a message links to at most ${MAX_UPLOADS_PER_MESSAGE} files` });
      }
      const notWaiting = uploads.find((upload) => !uploaded.has(upload) || uploaded.get(upload).session !== null);
      if (notWaiting) return json(res, 400, { error: `${notWaiting} isn't a file waiting for a new session` });
      if (body.repo !== undefined && body.repo !== null && !availableRepos().includes(body.repo)) {
        return json(res, 400, { error: `unknown repository ${body.repo}` });
      }
      if (!credentials.some((c) => c.kind === 'claude')) {
        return json(res, 409, { error: 'no Claude account configured' });
      }
      let starting;
      const item = body.work_item ? workItem(body.work_item) : undefined;
      if (body.work_item) {
        if (body.grants === undefined) return json(res, 400, { error: 'a session for a work item gives its starting set as grants' });
        if (!item) return json(res, 400, { error: "that isn't one of your work items" });
        if (item.state !== 'open') return json(res, 409, { error: `that item is ${item.state}, not open` });
      }
      if (body.grants !== undefined) {
        if (body.repo !== undefined || body.capabilities !== undefined) {
          return json(res, 400, { error: 'give the starting set as grants, or as repo and capabilities, not both' });
        }
        if (!Array.isArray(body.grants)) return json(res, 400, { error: 'grants is a list' });
        const id = randomUUID();
        const wanted = [...body.grants];
        if (item && !wanted.some((g) => g.capability === 'work' && g.params?.graph === item.graph_id)) {
          wanted.push({ capability: 'work', params: { graph: item.graph_id, level: 'track' } });
        }
        starting = buildStartingGrants(wanted, id);
        if (starting.error) return json(res, 400, { error: starting.error });
        starting.id = id;
      }
      const unknown = (body.capabilities ?? []).find((c) => !startingCapabilities().includes(c));
      if (unknown) return json(res, 400, { error: `a new session can start with ${startingCapabilities().join(', ')}, not ${unknown}` });
      const session = createSession({ ...body, starting });
      if (item) linkNewSession(item.id, session.data.id, req.headers['x-forwarded-user'] ?? 'bo0tzz');
      if (typeof body.model === 'string' && body.model) session.data.model = body.model;
      for (const tag of body.tags ?? []) createTagOnSession(session, tag);
      startAgent(session, startupDelay(body.prompt));
      if (/failing start/i.test(body.prompt)) failStart(session);
      if (/no room/i.test(body.prompt)) waitForRoom(session);
      if (/missing tools/i.test(body.prompt)) refuseTools(session);
      return json(res, 201, session.data);
    }
    if (parts.length === 2 && parts[1] === 'deleted' && method === 'GET') {
      return json(res, 200, [...sessions.values()].map((s) => s.data).filter((d) => d.deleted_at));
    }
    const session = sessions.get(parts[1]);
    if (!session) return json(res, 404, { error: 'session not found' });
    if (parts[2] === 'tags') return handleSessionTags(req, res, parts, session, { json, readBody });
    if (parts.length === 2 && method === 'GET') {
      if (Date.now() < slowSessionsUntil) await sleep(slowSessionsUntil - Date.now());
      return json(res, 200, session.data);
    }
    if (parts.length === 2 && method === 'PATCH') {
      const body = await readBody(req);
      if (body.title !== undefined) {
        const title = typeof body.title === 'string' ? body.title.trim() : '';
        if (!title || title.includes('\n') || title.length > 80) {
          return json(res, 400, { error: 'a title is one line of 1 to 80 characters' });
        }
        session.data.title = title;
      }
      if (typeof body.pinned === 'boolean') session.data.pinned = body.pinned;
      session.broadcast();
      return json(res, 200, session.data);
    }
    if (parts.length === 4 && parts[2] === 'history' && parts[3] === 'verify' && method === 'POST') {
      if (!session.data.history_unverified) return json(res, 409, { error: "its history isn't waiting to be verified" });
      session.data.history_unverified = false;
      session.broadcast();
      return json(res, 200, session.data);
    }
    if (parts.length === 3 && parts[2] === 'volume' && method === 'PUT') {
      const body = await readBody(req);
      session.data.volume_kept = body.kept === true;
      session.broadcast();
      return json(res, 200, session.data);
    }
    if (parts.length === 3 && parts[2] === 'read' && method === 'PUT') {
      const body = await readBody(req);
      if (!Number.isInteger(body.seq) || body.seq < 0) return json(res, 400, { error: 'seq must not be negative' });
      // Forward only, and pushed to every connection of the user's when it moves.
      if (body.seq > (session.data.read_seq ?? 0)) {
        session.data.read_seq = body.seq;
        session.push();
      }
      return json(res, 200, { seq: session.data.read_seq });
    }
    if (parts.length === 3 && parts[2] === 'review' && method === 'PUT') {
      const body = await readBody(req);
      if (!['off', 'required'].includes(body.review)) return json(res, 400, { error: 'review must be one of off, required' });
      session.data.review = body.review;
      session.broadcast();
      return json(res, 200, session.data);
    }
    if (parts.length === 3 && parts[2] === 'work-done' && method === 'GET') return json(res, 200, workDone(session.data.id));
    if (parts.length === 3 && parts[2] === 'waits' && method === 'GET') {
      return json(res, 200, [...waits.values()].filter((w) => w.session_id === session.data.id).sort((a, b) => a.until.localeCompare(b.until)));
    }
    if (parts.length === 4 && parts[2] === 'waits' && method === 'DELETE') {
      const wait = waits.get(parts[3]);
      if (!wait || wait.session_id !== session.data.id) return json(res, 404, { error: 'no such open wait' });
      waits.delete(wait.id);
      session.broadcast();
      return json(res, 200, { ...wait, ended_at: now(), ended: 'ended' });
    }
    if (parts.length === 3 && parts[2] === 'secret-requests' && method === 'GET') {
      return json(res, 200, [...secretRequests.values()].filter((r) => r.session_id === session.data.id));
    }
    // The sealed file of the user's form, which the runtime checks against the template and keys, keeps until the pod
    // has written it, and then tells the agent. The mock takes the pod's write as done at once.
    if (parts.length === 5 && parts[2] === 'secret-requests' && parts[4] === 'seal' && method === 'POST') {
      const request = secretRequests.get(parts[3]);
      if (!request || request.session_id !== session.data.id) return json(res, 404, { error: 'not found' });
      if (request.state !== 'open') return json(res, 400, { error: `the request is ${request.state} already` });
      const { sealed } = await readBody(req);
      if (typeof sealed !== 'string' || !sealed.includes('ENC[AES256_GCM')) return json(res, 400, { error: 'the sealed file isn’t a sops file' });
      Object.assign(request, { state: 'sealed', closed_at: now(), delivered_at: now() });
      broadcastSecretRequest(request);
      return json(res, 200, request);
    }
    if (parts.length === 5 && parts[2] === 'secret-requests' && parts[4] === 'decline' && method === 'POST') {
      const request = secretRequests.get(parts[3]);
      if (!request || request.session_id !== session.data.id) return json(res, 404, { error: 'not found' });
      if (request.state !== 'open') return json(res, 400, { error: 'the request isn’t open' });
      const { reason } = await readBody(req);
      Object.assign(request, { state: 'declined', closed_at: now(), reason: reason || undefined });
      broadcastSecretRequest(request);
      return json(res, 200, request);
    }
    if (parts.length === 3 && parts[2] === 'shown' && method === 'GET') {
      const mine = [...shownFiles.values(), ...shownPorts.values()].filter((f) => f.session_id === session.data.id);
      return json(res, 200, mine.sort((a, b) => a.created_at.localeCompare(b.created_at)).map(withPublication));
    }
    if ((parts.length === 5 || parts.length === 6) && parts[2] === 'shown' && parts[4] === 'publish' && method === 'POST') {
      const file = shownFiles.get(parts[3]);
      if (!file || file.session_id !== session.data.id) return json(res, 400, { error: { code: 'invalid', message: 'no such shown file in this session' } });
      if (file.retracted_at) return json(res, 400, { error: { code: 'invalid', message: "it's retracted" } });
      // With a publication, again only at that link while it's live.
      const keep = parts[5];
      const body = await readBody(req);
      const published = publishSnapshot(file, freezeShown(file), keep ? undefined : body.expires_at, keep, body.views);
      if (!published) {
        return json(res, 409, { error: { code: 'conflict', message: "its link ended meanwhile, so it isn't published: publish it again to pick how long a new one lasts" } });
      }
      return json(res, 200, publicPublication(published));
    }
    if (parts.length === 5 && parts[2] === 'shown' && parts[4] === 'open' && method === 'POST') {
      const file = shownFiles.get(parts[3]);
      if (!file || file.session_id !== session.data.id) return json(res, 400, { error: { code: 'invalid', message: 'no such shown file in this session' } });
      if (file.retracted_at) return json(res, 400, { error: { code: 'invalid', message: "it's retracted" } });
      const body = await readBody(req);
      const handler = [...BUILTIN_HANDLERS, ...ownerHandlers].find((h) => h.id === body.handler);
      if (!handler) return json(res, 404, { error: { code: 'not_found', message: 'no such handler' } });
      return json(res, 200, publicPublication(openShown(file, handler)));
    }
    if (parts.length === 3 && parts[2] === 'previews' && method === 'POST') {
      if (previewsOff) return json(res, 409, { error: { code: 'conflict', message: 'previews are off: the deployment has no preview domain' } });
      const body = await readBody(req);
      return json(res, 200, mintPreview(session.data.id, body, req.headers.origin ?? `http://${req.headers.host}`));
    }
    if (parts.length === 4 && parts[2] === 'shown' && method === 'GET') {
      const file = shownFiles.get(parts[3]);
      if (!file || file.session_id !== session.data.id) return json(res, 404, { error: { code: 'not_found', message: 'no such shown file' } });
      if (file.retracted_at) return json(res, 410, { error: { code: 'gone', message: `the agent took it back: ${file.retraction_reason}` } });
      file.gone = shownDeleted.has(file.id);
      const download = url.searchParams.has('download');
      if (!download && file.content_type !== 'image/png') {
        return json(res, 415, { error: { code: 'unsupported_type', message: 'only PNG, JPEG, GIF and WebP images show inline' } });
      }
      res.writeHead(200, {
        'content-type': download ? 'application/octet-stream' : file.content_type,
        'content-disposition': download ? `attachment; filename*=UTF-8''${encodeURIComponent(file.name)}` : 'inline',
        'x-content-type-options': 'nosniff',
        'content-security-policy': "default-src 'none'; sandbox",
      });
      return res.end(shownBytes.get(file.id));
    }
    if (parts.length === 3 && parts[2] === 'highlights' && method === 'GET') {
      return json(res, 200, [...highlights.values()].filter((h) => h.session_id === session.data.id));
    }
    if (parts.length === 5 && parts[2] === 'highlights' && parts[4] === 'seen' && method === 'POST') {
      const highlight = highlights.get(parts[3]);
      if (!highlight || highlight.session_id !== session.data.id) return json(res, 404, { error: 'not found' });
      // The user's alone: no turn starts and the agent isn't told.
      highlight.seen_at ??= now();
      broadcastHighlight(highlight);
      return json(res, 200, highlight);
    }
    if (parts.length === 5 && parts[2] === 'highlights' && parts[4] === 'snooze' && method === 'POST') {
      const highlight = highlights.get(parts[3]);
      if (!highlight || highlight.session_id !== session.data.id) return json(res, 404, { error: 'not found' });
      const { until } = await readBody(req);
      if (typeof until !== 'string' || Number.isNaN(Date.parse(until))) return json(res, 400, { error: 'until must be an RFC 3339 time' });
      // Like seen: no turn starts and the agent isn't told; it stays the agent's to retract.
      snoozeHighlight(highlight, until);
      return json(res, 200, highlight);
    }
    if (parts.length === 3 && parts[2] === 'debug-bundle' && method === 'GET') {
      const message = url.searchParams.get('message');
      const before = url.searchParams.get('before');
      const starts = session.log
        .map((entry, index) => ({ entry, index }))
        .filter(
          ({ entry }, i, all) =>
            entry.update.sessionUpdate === 'user_message_chunk' &&
            !entry.update._meta?.sloppod?.steering &&
            all.findIndex(({ entry: e }) => e.update.messageId === entry.update.messageId) === i,
        );
      const position = (id) => starts.findIndex(({ entry }) => entry.update.messageId === id);
      const chosen = message ? position(message) : before ? position(before) - 1 : starts.length - 1;
      if (chosen < 0) return json(res, 404, { error: 'not found' });
      const turnId = starts[chosen].entry.update.messageId;
      const turns = starts.slice(Math.max(0, chosen - 3), chosen + 1).map(({ entry, index }, k, window) => {
        const next = starts[starts.indexOf(window[k]) + 1];
        // As the runtime has them: each event with its sequence number and when it was recorded.
        const events = session.log
          .slice(index, next?.index)
          .map((e) => ({ seq: e._meta.sloppod.seq, at: new Date().toISOString(), update: e.update }));
        return { message_id: entry.update.messageId, model_calls: [{ request_id: `req_mock_${index}` }], events };
      });
      res.writeHead(200, {
        'content-type': 'application/json',
        'content-disposition': `attachment; filename="sloppod-debug-${session.data.id.slice(0, 8)}-${turnId.slice(0, 8)}.json"`,
      });
      return res.end(
        JSON.stringify({
          format: 'sloppod-debug-bundle/1',
          session: { id: session.data.id, agent: session.data.agent, model: session.model },
          turn: turnId,
          turns,
          transcript: { file: null, lines: [] },
          unavailable: [],
        }),
      );
    }
    if (parts.length === 3 && parts[2] === 'park' && method === 'POST') {
      if (session.data.phase === 'working' || session.data.phase === 'waiting') {
        return json(res, 409, { error: 'the session is in a turn; stop it or let it finish before parking' });
      }
      session.setPhase('parked');
      return json(res, 200, session.data);
    }
    // The agent restarts in its turn: its link goes, and the agent comes back and carries on, as the runtime tells it.
    if (parts.length === 3 && parts[2] === 'restart' && method === 'POST') {
      if (session.data.phase !== 'working' && session.data.phase !== 'waiting') {
        return json(res, 409, { error: 'no turn is running' });
      }
      if ((session.data.commands ?? 0) > 0) return json(res, 409, { error: "the agent's commands are running" });
      if (session.turn) {
        session.turn.restarted = true;
        cancelTurn(session);
      }
      session.setPhase('disconnected');
      setTimeout(() => {
        session.data.heard_at = now();
        session.setPhase('working');
      }, 200);
      return json(res, 200, session.data);
    }
    if (parts.length === 3 && parts[2] === 'archive' && method === 'POST') {
      if (session.data.phase === 'working' || session.data.phase === 'waiting') {
        return json(res, 409, { error: 'the session is in a turn; stop it or let it finish before parking' });
      }
      // The runtime archives it once its pod is gone; the mock has none to wait for.
      session.data.archived_at ??= now();
      delete session.data.unpushed_work;
      delete session.data.status;
      session.setPhase('parked');
      return json(res, 200, session.data);
    }
    if (parts.length === 3 && parts[2] === 'wake' && method === 'POST' && session.data.deleted_at) {
      return json(res, 409, { error: 'the session is deleted; restore it first' });
    }
    if (parts.length === 3 && parts[2] === 'wake' && method === 'POST') {
      if (session.data.phase === 'parked') {
        session.setPhase('starting');
        startAgent(session, DELAY * 8);
      }
      return json(res, 200, session.data);
    }
    if (parts.length === 3 && parts[2] === 'repos' && method === 'POST') {
      const body = await readBody(req);
      if (body.credential) return addRepoAs(res, session, body);
      if (!availableRepos().includes(body.repo)) return json(res, 400, { error: `unknown repository ${body.repo}` });
      const granted = hasRepoGrant(session, body.repo);
      grantRepo(session, body.repo);
      if (!granted) {
        void notifyAgent(
          session,
          `sloppod: the user gave this session write access to ${body.repo}.`,
          `Thanks, I can push to ${body.repo} now.`,
        );
      }
      return json(res, 200, session.data);
    }
    if (parts.length === 3 && parts[2] === 'grants' && method === 'POST') {
      const body = await readBody(req);
      // A built-in, one of the user's own by its name, or a server a source offers, which becomes one.
      if (body.params?.offered) {
        const adopted = adoptOffered(body.capability, body.params.offered);
        if (adopted.error) return json(res, adopted.status, { error: adopted.error });
        body.capability = adopted.definition.name;
      }
      const own = definitions.find((d) => d.name === body.capability);
      if (body.capability === 'work') {
        const graph = workGraphs.find((g) => g.id === body.params?.graph);
        if (!graph) return json(res, 400, { error: "that isn't one of your work graphs" });
        const level = body.params.level ?? 'track';
        if (!['read', 'track', 'plan'].includes(level)) return json(res, 400, { error: '`level` is read, track or plan' });
        if (session.data.grants.some((grant) => grant.capability === 'work' && grant.params.graph === graph.id)) {
          return json(res, 409, { error: 'the session already has work' });
        }
        session.data.grants.push(newGrant('work', { graph: graph.id, name: graph.name, level }, workDescription(graph, level), body.expires_at));
        session.broadcast();
        void notifyAgent(session, 'sloppod: the user granted this session work.', 'Thanks, I can see the work graph now.');
        return json(res, 201, session.data);
      }
      if (body.capability === 'namespace') {
        const checked = checkQuota(body.params?.quota);
        if (checked.error) return json(res, 400, { error: checked.error });
        const namespace = `sloppod-s-${session.data.id}`;
        const description = namespaceDescription(namespace, checked.quota);
        const held = session.data.grants.find((grant) => grant.capability === 'namespace');
        // Another quota for the one it has changes it in place.
        if (held) Object.assign(held, { params: { ...held.params, quota: checked.quota }, description });
        else session.data.grants.push(newGrant('namespace', { namespace, quota: checked.quota }, description, body.expires_at));
        session.broadcast();
        void notifyAgent(session, 'sloppod: the user granted this session namespace.', 'Thanks, I have a namespace of my own now.');
        return json(res, 201, session.data);
      }
      if (body.capability === 'kube') {

        const checked = checkKube(body.params);
        if (checked.error) return json(res, 400, { error: checked.error });
        if (body.params.checked && body.params.checked !== checked.checked) {
          return json(res, 409, { error: 'what this grant reaches changed since it was checked; check it again' });
        }
        const latest = Date.now() + KUBE.max_write_hours * 3600_000;
        if (checked.writes && body.expires_at && Date.parse(body.expires_at) > latest + 60_000) {
          return json(res, 400, { error: `Kubernetes access that writes runs for at most ${KUBE.max_write_hours} hours at a time` });
        }
        const expires = checked.writes && !body.expires_at ? new Date(latest).toISOString() : body.expires_at;
        const beware = checked.warnings.length ? ` Beware: it ${checked.warnings.join('; ')}.` : '';
        session.data.grants.push(newGrant('kube', checked.params, checked.description + beware, expires));
        session.broadcast();
        void notifyAgent(session, 'sloppod: the user granted this session kube.', 'Thanks, I can reach the Kubernetes API now.');
        return json(res, 201, session.data);
      }
      if (body.capability === 'host') {
        const host = String(body.params?.host ?? '').trim().toLowerCase();
        if (!/^[a-z0-9-]+(\.[a-z0-9-]+)+$/.test(host)) return json(res, 400, { error: `${JSON.stringify(host)} isn't a host's name` });
        if (session.data.grants.some((grant) => grant.capability === 'host' && grant.params.host === host)) {
          return json(res, 409, { error: `the session already reaches ${host} directly` });
        }
        session.data.grants.push(newGrant('host', { host }, hostDescription(host), body.expires_at));
        session.broadcast();
        void notifyAgent(session, `sloppod: the user granted this session host ${host}.`, `Thanks, I reach ${host} now.`);
        return json(res, 201, session.data);
      }
      if (!grantable[body.capability] && !own) {
        return json(res, 400, { error: `${body.capability} can't be granted here; repositories are added with POST /sessions/{id}/repos` });
      }
      if (session.data.grants.some((grant) => grant.capability === body.capability)) {
        return json(res, 409, { error: `the session already has ${body.capability}` });
      }
      if (body.expires_at && Date.parse(body.expires_at) <= Date.now()) return json(res, 400, { error: 'expires_at is in the past' });
      session.data.grants.push(
        own
          ? newGrant(body.capability, { definition: own.id, description: own.description }, own.description, body.expires_at)
          : newGrant(body.capability, {}, grantable[body.capability], body.expires_at),
      );
      session.broadcast();
      void notifyAgent(session, `sloppod: the user granted this session ${body.capability}.`, `Thanks, I have ${body.capability} now.`);
      return json(res, 201, session.data);
    }
    if (parts.length === 4 && parts[2] === 'grants' && (method === 'PATCH' || method === 'DELETE')) {
      const index = session.data.grants.findIndex((grant) => grant.id === parts[3]);
      if (index < 0) return json(res, 404, { error: 'not found' });
      const grant = session.data.grants[index];
      if (method === 'DELETE') {
        session.data.grants.splice(index, 1);
        session.broadcast();
        void notifyAgent(session, `sloppod: the user revoked this session's grant ${grant.capability}.`, 'Understood.');
        return json(res, 200, session.data);
      }
      const body = await readBody(req);
      if (!body.narrow && body.expires_at === undefined && body.credentials === undefined) {
        return json(res, 400, { error: 'give expires_at, narrow or credentials' });
      }
      const kind = accountKinds[grant.capability];
      if (body.credentials !== undefined) {
        if (!kind) return json(res, 400, { error: `a ${grant.capability} grant doesn't name accounts` });
        if (!Array.isArray(body.credentials) || body.credentials.length === 0) {
          return json(res, 400, { error: 'a model grant names at least one account' });
        }
        const unknown = body.credentials.find((id) => !credentials.some((c) => c.id === id && c.kind === kind));
        if (unknown) return json(res, 400, { error: `${unknown} isn't one of your ${kind} credentials` });
        if (new Set(body.credentials).size !== body.credentials.length) return json(res, 400, { error: 'an account is in the list twice' });
      }
      if (body.expires_at && Date.parse(body.expires_at) <= Date.now()) {
        return json(res, 400, { error: 'expires_at is in the past; revoke the grant instead' });
      }
      if (body.narrow && !(grant.capability === 'repo' && grant.params.access === 'rw')) {
        return json(res, 400, { error: "this grant can't be narrowed" });
      }
      if (body.narrow) {
        grant.params = { repo: grant.params.repo, access: 'ro' };
        grant.description = `${grant.params.repo}: read only.`;
      }
      if (body.credentials) grant.params = { ...grant.params, credentials: body.credentials };
      if (body.expires_at === null) delete grant.expires_at;
      else if (body.expires_at) grant.expires_at = body.expires_at;
      if (body.expires_at !== undefined) delete grant.idle_for;
      session.broadcast();
      void notifyAgent(session, `sloppod: the user changed this session's grant ${grant.capability}.`, 'Noted.');
      return json(res, 200, session.data);
    }
    if (parts.length === 2 && method === 'DELETE') {
      // Its sub-sessions go with it, at any depth, also below ones already deleted.
      const tree = [session];
      for (let i = 0; i < tree.length; i++) {
        for (const other of sessions.values()) {
          if (other.data.parent_id === tree[i].data.id) tree.push(other);
        }
      }
      for (const doomed of tree.filter((s) => s === session || !s.data.deleted_at)) {
        cancelTurn(doomed);
        doomed.data.deleted_at = now();
        doomed.setPhase('parked');
      }
      res.writeHead(204).end();
      return;
    }
    if (parts.length === 3 && parts[2] === 'restore' && method === 'POST') {
      if (!session.data.deleted_at) return json(res, 404, { error: 'not found' });
      delete session.data.deleted_at;
      session.broadcast();
      return json(res, 200, session.data);
    }
  }

  if (parts[0] === 'proposals') {
    if (parts.length === 1 && method === 'GET') {
      const sessionId = url.searchParams.get('session');
      const status = url.searchParams.get('status');
      const list = [...proposals.values()]
        .filter((p) => (!sessionId || p.session_id === sessionId) && (!status || p.status === status))
        .map(publicProposal);
      json(res, 200, list);
      if (sessionId) proposeOnLoad?.served();
      return;
    }
    const proposal = proposals.get(parts[1]);
    if (!proposal) return json(res, 404, { error: 'proposal not found' });
    if (parts.length === 2 && method === 'GET') {
      if (proposalDetailDelay) await sleep(proposalDetailDelay);
      if (proposal.kind === 'sloppod.skill.save') return json(res, 200, { ...proposal, ...proposedSkillDetail(proposal.payload) });
      if (proposal.kind === 'sloppod.shown.publish') {
        const live = [...publications.values()].find((p) => p.shown_id === proposal.payload.shown && !p.revoked_at);
        return json(res, 200, { ...proposal, previous_snapshot: live?.snapshot ?? null, previous_content_type: (live && snapshots.get(live.snapshot)?.type) ?? null, files: Object.entries(snapshots.get(proposal.payload.snapshot)?.files ?? {}).map(([path, f]) => ({ path, content_type: f.type, size: f.bytes.length })) });
      }
      if (proposal.kind !== 'sloppod.repo.act_as_owner') return json(res, 200, proposal);
      // As the runtime's detail: the tokens the user can pick from.
      const tokens = credentials
        .filter((c) => isRepoToken(c) && c.config.account !== 'bot' && (c.config.host ?? null) === forgeHost(proposal.payload.repo))
        .map((c) => ({ id: c.id, name: c.name, login: c.config.login }));
      return json(res, 200, { ...proposal, tokens });
    }
    if (parts.length === 3 && parts[2] === 'reviews' && method === 'GET') return json(res, 200, reviews.get(proposal.id) ?? []);
    if (parts.length === 3 && parts[2] === 'change-requests' && method === 'GET') return json(res, 200, changeRequests.get(proposal.id) ?? []);
    if (parts.length === 3 && method === 'POST' && (parts[2] === 'approve' || parts[2] === 'reject')) {
      if (proposal.status !== 'pending') return json(res, 409, { error: `proposal is already ${proposal.status}` });
      const body = await readBody(req);
      const session = sessions.get(proposal.session_id);
      let notice;
      let ack;
      if (parts[2] === 'reject') {
        // As the runtime: comments on lines go only with a change, on the version the user saw, to its agent.
        const comments = (body.comments ?? []).map((comment, index) => ({ id: `c${index + 1}`, ...comment, side: comment.side ?? 'new' }));
        if (comments.length > 0) {
          if (proposal.kind !== 'github.pr.create' && proposal.kind !== 'github.stack.create') {
            return json(res, 400, { error: 'only a change, like a pull request or a stack, takes comments on lines' });
          }
          if ((url.searchParams.get('seen') ?? '') !== (proposal.version ?? '')) return json(res, 409, { error: 'the proposal changed since it was shown' });
        }
        proposal.status = 'rejected';
        proposal.decided_at = now();
        if (body.reason) proposal.reason = body.reason;
        if (comments.length > 0) {
          // Kept with it as a request already answered, as the runtime keeps them.
          const requests = changeRequests.get(proposal.id) ?? [];
          requests.push({
            id: randomUUID(),
            version: proposal.version ?? '',
            ...(body.reason ? { note: body.reason } : {}),
            comments,
            requested_by: 'dev',
            created_at: now(),
            answered_at: now(),
          });
          changeRequests.set(proposal.id, requests);
        }
        const listed = comments
          .map((c) => `- [${c.id}] ${c.path}:${c.line}${c.end_line ? `-${c.end_line}` : ''}${c.side === 'old' ? ' (removed lines)' : ''}${c.head ? ` on ${c.head}` : ''}: ${c.body}`)
          .join('\n');
        notice = `Your proposal was rejected${body.reason ? `: ${body.reason}` : '.'}${listed ? `\n\n${listed}` : ''}`;
        ack = "Understood, I'll leave that be.";
      } else {
        return json(res, 200, approve(proposal, body, 'dev'));
      }
      broadcastProposal(proposal);
      if (session) void notifyAgent(session, notice, ack);
      return json(res, 200, publicProposal(proposal));
    }
  }

  return json(res, 404, { error: 'not found' });
}

/** What an update does, in a few words, as the runtime says it in a result. */
function didOf(update) {
  const parts = [];
  if (update.comment) parts.push('commented');
  if (update.close) parts.push('closed');
  if (update.reopen) parts.push('reopened');
  if (update.ready) parts.push('marked ready');
  if (update.title) parts.push('retitled');
  return parts.join(', ');
}

/** What the runtime last saw of pull requests, by `repo#number`: `{state, checks, failing}`. */
const pullStates = new Map();
/** When each of them was last seen to change, as `pull_watches.updated_at`. */
const pullSeenAt = new Map();

/** The issues and pull requests a session acted on, from its executed proposals: as the runtime builds them. */
function workDone(sessionId) {
  const items = new Map();
  const executed = [...proposals.values()]
    .filter((p) => p.session_id === sessionId && p.status === 'executed' && p.result)
    .sort((a, b) => String(a.decided_at ?? a.created_at).localeCompare(String(b.decided_at ?? b.created_at)));
  for (const proposal of executed) {
    const repo = String(proposal.payload.repo ?? '').toLowerCase();
    const at = proposal.decided_at ?? proposal.created_at;
    const note = (number, pullRequest, title, did) => {
      const key = `${repo}#${number}`;
      const item = items.get(key) ?? { repo, number, pullRequest: false, did: [] };
      item.pullRequest ||= pullRequest;
      if (title) item.title = title;
      for (const what of did.split(', ').filter(Boolean)) if (!item.did.includes(what)) item.did.push(what);
      item.at = at;
      items.set(key, item);
    };
    if (proposal.kind === 'github.pr.create') note(proposal.result.number, true, proposal.payload.title, 'opened');
    if (proposal.kind === 'github.stack.create') {
      proposal.result.pull_requests.forEach((pull, i) => note(pull.number, true, proposal.payload.pull_requests[i]?.title, 'opened'));
    }
    if (proposal.kind === 'github.issue.create') for (const issue of proposal.result.issues) note(issue.number, false, issue.title, 'filed');
    if (proposal.kind === 'github.issue.update' || proposal.kind === 'github.pr.update') {
      for (const done of proposal.result.updated) {
        const update = proposal.payload.updates.find((u) => u.number === done.number);
        note(done.number, proposal.kind === 'github.pr.update', update?.title, done.did ?? '');
      }
    }
  }
  return [...items.values()]
    .sort((a, b) => String(b.at).localeCompare(String(a.at)) || a.repo.localeCompare(b.repo) || a.number - b.number)
    .map((item) => ({
      repo: item.repo,
      number: item.number,
      kind: item.pullRequest ? 'pull_request' : 'issue',
      ...(item.title ? { title: item.title } : {}),
      url: (item.pullRequest ? pullUrl : issueUrl)(item.repo, item.number),
      did: item.did,
      at: item.at,
      ...(item.pullRequest && pullStates.has(`${item.repo}#${item.number}`) ? { state: pullStates.get(`${item.repo}#${item.number}`) } : {}),
    }));
}


/** The user's visits (#137), as `user_settings` keeps them: when they were last seen, and when their last visit ended. */
const visit = { seen_at: null, last_visit: null };
const VISIT_GAP_MS = 30 * 60_000;
/** Sessions' failures, as `session_failures` keeps them: `{session_id, title, description?, at}`. */
const failures = [];

/** The home page's dashboard (`GET /api/v1/dashboard`), as the runtime gathers it. */
function dashboard(sinceParam, runId) {
  const anchored = runId ? autopilotRun(runId) : undefined;
  // A run's view counts from its start, and keeps to its sessions and the items it started them for.
  const scope = anchored && {
    sessions: [...new Set([...anchored.run.sessions.map((s) => s.session_id), anchored.run.groomer, anchored.run.digest_session].filter(Boolean))],
    items: anchored.run.sessions.map((s) => s.item_id).filter(Boolean),
  };
  const since = anchored?.run.started_at ?? sinceParam ?? visit.last_visit ?? new Date(Date.now() - 24 * 3600_000).toISOString();
  const after = (at) => Boolean(at) && Date.parse(at) > Date.parse(since);
  const work = (id) => sessions.get(id)?.data.kind === 'work' && !sessions.get(id)?.data.deleted_at && (!scope || scope.sessions.includes(id));
  const all = [...proposals.values()].filter((p) => work(p.session_id)).sort((a, b) => a.created_at.localeCompare(b.created_at));
  const weekAgo = Date.now() - 7 * 24 * 3600_000;
  const shown = all.filter(
    (p) =>
      ['in_review', 'changes_requested', 'pending'].includes(p.status) ||
      (p.status === 'failed' &&
        Date.parse(p.decided_at ?? p.created_at) > weekAgo &&
        !all.some((later) => later.session_id === p.session_id && later.created_at > p.created_at)) ||
      (p.status === 'executed' && after(p.decided_at)),
  );
  const latestReview = (id) => {
    const rounds = reviews.get(id) ?? [];
    const last = rounds[rounds.length - 1];
    return last ? { round: last.round, ...(last.verdict ? { verdict: last.verdict } : {}), ...(last.summary ? { summary: last.summary } : {}) } : undefined;
  };
  const questions = [...sessions.values()]
    .filter((s) => work(s.data.id))
    .flatMap((s) =>
      [...s.pending.values()]
        .filter((p) => p.method === 'elicitation/create' && p.params._meta?.sloppod?.questionId)
        .map((p) => ({ id: p.params._meta.sloppod.questionId, session_id: s.data.id, questions: [p.params.message], asked_at: p.at })),
    )
    .sort((a, b) => a.asked_at.localeCompare(b.asked_at));
  const failed = new Map();
  for (const failure of failures.filter((f) => work(f.session_id) && after(f.at)).sort((a, b) => a.at.localeCompare(b.at))) {
    failed.set(failure.session_id, { ...failure, count: (failed.get(failure.session_id)?.count ?? 0) + 1 });
  }
  const merged = all
    .filter((p) => p.status === 'executed' && (p.kind === 'github.pr.create' || p.kind === 'github.stack.create'))
    .flatMap((p) =>
      p.kind === 'github.pr.create'
        ? [{ p, number: p.result.number, url: p.result.url, title: p.payload.title }]
        : p.result.pull_requests.map((pull, i) => ({ p, number: pull.number, url: pull.url, title: p.payload.pull_requests[i]?.title })),
    )
    .map(({ p, number, url, title }) => ({ p, number, url, title, key: `${p.payload.repo.toLowerCase()}#${number}` }))
    .filter(({ key }) => pullStates.get(key)?.state === 'merged' && after(pullSeenAt.get(key)))
    .map(({ p, number, url, title, key }) => ({ session_id: p.session_id, repo: p.payload.repo.toLowerCase(), number, title, url, at: pullSeenAt.get(key) }))
    .sort((a, b) => b.at.localeCompare(a.at));
  const { unfinished, done_items } = dashboardItems(since, scope);
  const named = new Set([
    ...shown.map((p) => p.session_id),
    ...questions.map((q) => q.session_id),
    ...failed.keys(),
    ...merged.map((m) => m.session_id),
    ...unfinished.map((u) => u.session_id).filter(Boolean),
    ...(scope?.sessions ?? []),
  ]);
  const summaries = {};
  for (const id of named) {
    const data = sessions.get(id)?.data;
    if (!data) continue;
    const report = all.filter((p) => p.session_id === id && p.kind === 'sloppod.session.report').at(-1);
    if (data.finished) summaries[id] = { text: data.finished.summary, source: 'finish', at: data.finished.at };
    else if (report) summaries[id] = { text: report.payload.summary, source: 'report', at: report.created_at };
    else if (data.status) summaries[id] = { text: data.status.text, source: 'status', at: data.status.at };
  }
  return {
    since,
    last_visit: visit.last_visit,
    proposals: shown.map((p) => ({ ...publicProposal(p), ...(latestReview(p.id) ? { review: latestReview(p.id) } : {}) })),
    questions,
    failures: [...failed.values()].map(({ session_id, title, description, at, count }) => ({ session_id, title, ...(description ? { description } : {}), at, count })),
    merged,
    unfinished,
    done_items,
    summaries,
    runs: autopilotStopped(since),
    sign_ins: lapsedSignIns(),
    rejected: credentials.filter((c) => c.rejected),
    ...(anchored ? { run: runView(anchored, scope) } : {}),
  };
}


const WINDOW_MS = 5 * 3600_000;

/** The run a dashboard is anchored on, as the runtime shows it: its windows, its week and its digest (#137). */
function runView({ run, digestOn, graph }, scope) {
  const stopped = run.stopped_at ?? now();
  const first = run.quota_at_start?.five_hour;
  let windows;
  if (first) {
    let to = first.resets_at && Date.parse(first.resets_at) > Date.parse(run.started_at) ? Date.parse(first.resets_at) : Date.parse(run.started_at) + WINDOW_MS;
    windows = [];
    for (;;) {
      windows.push({ from: new Date(to - WINDOW_MS).toISOString(), to: new Date(to).toISOString() });
      if (to >= Date.parse(stopped) || windows.length >= 34) break;
      to += WINDOW_MS;
    }
  }
  const start = run.quota_at_start?.seven_day;
  const stop = run.quota_at_stop?.seven_day;
  let week;
  if (start?.utilization != null && stop?.utilization != null) {
    const reset_during =
      start.resets_at && stop.resets_at ? Math.abs(Date.parse(stop.resets_at) - Date.parse(start.resets_at)) > 3600_000 : stop.utilization < start.utilization;
    week = { at_start: start.utilization, at_stop: stop.utilization, reset_during, ...(reset_during ? {} : { spent: Math.max(0, stop.utilization - start.utilization) }) };
  }
  const digest = { on: digestOn };
  for (const [key, field] of [['session_id', 'digest_session'], ['text', 'digest'], ['at', 'digest_at'], ['error', 'digest_error']]) {
    if (run[field]) digest[key] = run[field];
  }
  const account = credentials.find((c) => c.id === run.account);
  return {
    id: run.id,
    graph_id: run.graph_id,
    graph,
    account: run.account,
    ...(account ? { account_name: account.name } : {}),
    started_at: run.started_at,
    ends_at: run.ends_at,
    ...(run.stopped_at ? { stopped_at: run.stopped_at } : {}),
    ...(run.stop_reason ? { stop_reason: run.stop_reason } : {}),
    ...(run.target ? { target: run.target } : {}),
    sessions: scope.sessions,
    ...(windows ? { windows } : {}),
    ...(week ? { week } : {}),
    digest,
  };
}
/** Approves a proposal; like the runtime, it answers right away and the outcome follows as a proposal update. */
function approve(proposal, body, decidedBy) {
  const session = sessions.get(proposal.session_id);
  proposal.decided_at = now();
  proposal.decided_by = decidedBy;
  let notice;
  let ack;
  if (proposal.kind === 'github.pr.create') {
    if (typeof body.title === 'string') proposal.payload.title = body.title;
    if (typeof body.body === 'string') proposal.payload.body = body.body;
    if (typeof body.auto_merge === 'boolean') proposal.payload.auto_merge = body.auto_merge;
    const number = 100 + proposals.size;
    proposal.status = 'executed';
    proposal.result = { url: pullUrl(proposal.payload.repo, number), number };
    notice = `Your pull request was approved and opened: ${proposal.result.url}`;
    ack = 'Great, the pull request is open.';
  } else if (proposal.kind === 'github.stack.create') {
    if (typeof body.auto_merge === 'boolean') proposal.payload.auto_merge = body.auto_merge;
    const opened = proposal.payload.pull_requests.map((_, index) => {
      const number = 300 + proposals.size * 10 + index;
      return { url: pullUrl(proposal.payload.repo, number), number };
    });
    proposal.status = 'executed';
    const merging = proposal.payload.auto_merge ? ' The stack merges once its required checks pass.' : '';
    proposal.result = { pull_requests: opened, stack: 7, auto_merge: Boolean(proposal.payload.auto_merge), message: `Opened ${opened.map((p) => p.url).join(', ')} as stack #7.${merging}` };
    notice = `Your stack was approved. ${proposal.result.message}`;
    ack = 'Great, the stack is open.';
  } else if (proposal.kind === 'github.pr.merge') {
    proposal.status = 'executed';
    proposal.result = { url: proposal.payload.url, number: proposal.payload.number, auto_merge: true, message: `${proposal.payload.url} merges once its required checks pass.` };
    notice = `Your proposal was approved and done. ${proposal.result.message}`;
    ack = 'Good, it merges once its checks pass.';
  } else if (proposal.kind === 'github.issue.update') {
    if (Array.isArray(body.updates)) proposal.payload.updates = body.updates;
    const updated = proposal.payload.updates.map((u, index) => ({ number: u.number, did: didOf(u), index }));
    proposal.status = 'executed';
    proposal.result = { updated, failed: [], message: `Updated ${updated.map((u) => `#${u.number}`).join(', ')}.` };
    notice = `Your issue updates were approved and made: ${proposal.result.message}`;
    ack = 'Thanks, the tracker is tidy.';
  } else if (proposal.kind === 'github.pr.update') {
    if (Array.isArray(body.updates)) proposal.payload.updates = body.updates;
    const updated = proposal.payload.updates.map((u, index) => ({ number: u.number, did: didOf(u), index }));
    proposal.status = 'executed';
    proposal.result = { updated, failed: [], message: `Updated ${updated.map((u) => `#${u.number}`).join(', ')}.` };
    notice = `Your pull request updates were approved and made: ${proposal.result.message}`;
    ack = 'Thanks, the pull requests are tidy.';
  } else if (proposal.kind === 'github.issue.create') {
    if (Array.isArray(body.issues)) proposal.payload.issues = body.issues;
    const filed = proposal.payload.issues.map((issue, index) => {
      const number = 200 + proposals.size * 10 + index;
      return { title: issue.title, url: issueUrl(proposal.payload.repo, number), number };
    });
    proposal.status = 'executed';
    proposal.result = { issues: filed, failed: [], message: `Filed ${filed.map((i) => `#${i.number}`).join(', ')}.` };
    notice = `Your issues were approved and filed: ${filed.map((i) => i.url).join(', ')}`;
    ack = 'Thanks, the issues are filed.';
  } else if (proposal.kind === 'sloppod.repo.act_as_owner') {
    if (typeof body.credential === 'string') proposal.payload.credential = body.credential;
    const token = credentials.find((c) => c.id === proposal.payload.credential && isRepoToken(c));
    const repo = proposal.payload.repo;
    if (!token || !token.config.repositories.includes(repo)) {
      proposal.status = 'failed';
      proposal.error = `the token doesn't reach ${repo}`;
      notice = `Your proposal was approved, but carrying it out failed: ${proposal.error}`;
      ack = 'I see.';
    } else {
      proposal.status = 'executed';
      proposal.result = { login: token.config.login };
      if (session) {
        grantRepo(session, repo);
        const grant = session.data.grants.find((g) => g.capability === 'repo' && g.params.repo === repo);
        actAsToken(grant, token);
        session.broadcast();
      }
      notice = `On ${repo} you now act as ${token.config.login}.`;
      ack = `Thanks, on ${repo} I now act as ${token.config.login}.`;
    }
  } else if (proposal.kind === 'sloppod.grant.request') {
    if ('expires_at' in body) proposal.payload.expires_at = body.expires_at;
    if (body.scope === 'owner' && proposal.payload.capability === 'host') {
      proposal.payload.scope = 'owner';
      const host = proposal.payload.params.host;
      if (!ownerHosts.some((h) => h.host === host)) ownerHosts.push({ host, proposal_id: proposal.id, added_at: now() });
      proposal.status = 'executed';
      notice = `All your sessions now reach ${host} directly.`;
      ack = `Thanks, I reach ${host} now.`;
    } else {
      const { capability, params, description, expires_at } = proposal.payload;
      proposal.status = 'executed';
      if (session) {
        session.data.grants.push(newGrant(capability, params, description, expires_at ?? undefined));
        session.broadcast();
      }
      notice = `This session now has ${capability}: ${description}`;
      ack = `Thanks, I have ${capability} now.`;
    }
  } else if (proposal.kind === 'sloppod.skill.save') {
    const saved = saveProposedSkill(proposal.payload);
    if (saved.error) {
      proposal.status = 'failed';
      proposal.error = saved.error;
      notice = `Your proposal was approved, but carrying it out failed: ${saved.error}`;
      ack = 'I see.';
    } else {
      proposal.status = 'executed';
      proposal.result = { id: saved.id, message: `The user has the skill ${proposal.payload.name} now.` };
      notice = `Your skill proposal was approved: ${proposal.result.message}`;
      ack = 'Thanks, the skill is yours now.';
    }
  } else if (proposal.kind === 'sloppod.shown.publish') {
    // As the runtime: a site only from a review that listed all its files.
    if (proposal.payload.site && body.reviewed_files !== proposal.payload.files) {
      proposal.status = 'failed';
      proposal.error = 'a site is approved from a review that lists every one of its files';
      notice = `Your proposal was approved, but carrying it out failed: ${proposal.error}`;
      ack = 'I see.';
    } else {
      const file = shownFiles.get(proposal.payload.shown);
      const publication = publishSnapshot(file, proposal.payload.snapshot, body.expires_at);
      proposal.status = 'executed';
      proposal.result = { message: `${file.name} is published at a public link (publication ${publication.id}).`, publication: publication.id };
      notice = `Your proposal was approved and done. ${proposal.result.message}`;
      ack = 'Thanks, it is published.';
    }
  } else if (proposal.kind === 'sloppod.tag.create') {
    proposal.status = 'executed';
    const message = session ? createTagOnSession(session, proposal.payload.name) : '';
    if (session) session.broadcast();
    proposal.result = { message };
    notice = `Your proposal was approved and done. ${message}`;
    ack = 'Thanks, the session is tagged.';
  } else if (proposal.kind === 'sloppod.repo.grant') {
    proposal.status = 'executed';
    if (session) grantRepo(session, proposal.payload.repo);
    const bot = credentials.find((c) => c.id === proposal.payload.credential);
    if (session && bot) {
      actAsToken(session.data.grants.find((g) => g.capability === 'repo' && g.params.repo === proposal.payload.repo), bot);
      session.broadcast();
    }
    notice = `You now have write access to ${proposal.payload.repo} on ${proposal.payload.branch}.`;
    ack = `Thanks, I can push to ${proposal.payload.repo} now.`;
  } else {
    proposal.status = 'executed';
    notice = `Your ${proposal.kind} proposal was approved.`;
    ack = 'Thanks.';
  }
  // Like the runtime, approving answers right away and the outcome follows as a proposal update.
  const approved = { ...publicProposal(proposal), status: 'approved', result: undefined };
  setTimeout(() => {
    broadcastProposal(proposal);
    if (session) void notifyAgent(session, notice, ack);
  }, DELAY * 4);
  return approved;
}

/** Standing approvals (`{ id, kind, target, edits, expires_at }`); matching proposals are approved as they're made. */
const standingApprovals = [];

function applyStandingApproval(proposal) {
  const match = standingApprovals.find(
    (a) =>
      a.kind === proposal.kind &&
      a.session_id === proposal.session_id &&
      (!a.target || a.target.toLowerCase() === String(proposal.payload.repo ?? '').toLowerCase()) &&
      (!a.expires_at || Date.parse(a.expires_at) > Date.now()),
  );
  if (match) broadcastProposal(approve(proposal, match.edits ?? {}, `standing-approval:${match.id}`));
}

function handleStandingApprovals(req, res, parts) {
  const method = req.method;
  if (parts.length === 1 && method === 'GET') return json(res, 200, standingApprovals);
  if (parts.length === 1 && method === 'POST') {
    return readBody(req).then((body) => {
      if (!body.session_id) return json(res, 400, { error: 'a standing approval is for one session; give its session_id' });
      const approval = { id: randomUUID(), kind: body.kind, session_id: body.session_id, target: body.target, edits: body.edits ?? {}, expires_at: body.expires_at, created_at: now() };
      standingApprovals.push(approval);
      return json(res, 201, approval);
    });
  }
  if (parts.length === 2 && method === 'DELETE') {
    const index = standingApprovals.findIndex((a) => a.id === parts[1]);
    if (index < 0) return json(res, 404, { error: 'not found' });
    standingApprovals.splice(index, 1);
    res.writeHead(204).end();
    return;
  }
  return json(res, 404, { error: 'not found' });
}

const CREDENTIAL_CONFIG = { claude: [], 'github-app': ['app_id'], memini: ['url'], chatgpt: [], 'github-user': [], forgejo: ['url', 'account'], token: [], endpoint: ['url', 'models'] };

/** Names a definition can't take: the built-in capabilities' (the runtime's `capability::BUILTIN`) and the MCP servers sloppod serves itself. */
const RESERVED_NAMES = ['model', 'github', 'packages', 'docs', 'codex', 'repo', 'memory', 'sloppod', 'memini'];

/** Why a new definition is refused, as the runtime does, or null. */
function definitionProblem(body) {
  const name = String(body.name ?? '');
  if (!/^[a-z][a-z0-9-]{0,31}$/.test(name)) {
    return 'a name is 1 to 32 lowercase letters, digits and dashes, starting with a letter';
  }
  if (RESERVED_NAMES.includes(name)) return `${name} is a name sloppod uses; pick another`;
  if (!String(body.description ?? '').trim()) return 'give the capability a description';
  let url;
  try {
    url = new URL(String(body.mcp_url ?? ''));
  } catch {
    return 'the MCP server needs an http or https URL';
  }
  if (!['http:', 'https:'].includes(url.protocol)) return 'the MCP server needs an http or https URL';
  if (url.username || url.password) return 'the URL must not have credentials in it; attach a token credential instead';
  if (body.credential_id && !credentials.some((c) => c.id === body.credential_id && c.kind === 'token')) {
    return "that isn't one of your token credentials";
  }
  return null;
}

/** A definition as the runtime lists it: a sourced one at its object's URL, and whether that's available. */
function shownDefinition(definition) {
  if (!definition.source) return definition;
  const server = offered.find((o) => o.reference === definition.source.reference);
  return { ...definition, mcp_url: server?.url || definition.mcp_url, available: server?.available ?? false };
}

/** The user's definition following an offered server, added under `name` when they have none: granting a server that
 * needs no credential straight from the offer, as the runtime's `definitions::adopt`. */
function adoptOffered(name, reference) {
  const had = definitions.find((d) => d.source?.reference === reference);
  if (had) return { definition: had };
  const server = offered.find((o) => o.reference === reference);
  if (!server) return { status: 404, error: `no source offers ${reference}` };
  if (server.headers.length > 0) {
    return { status: 400, error: `${server.name} takes ${server.headers.join(', ')}: add it in Settings with a token credential for it first` };
  }
  const description = `The ${server.name} MCP server (${server.kind} ${server.object})`;
  const problem = definitionProblem({ name, description, mcp_url: 'https://offered.invalid/' });
  if (problem) return { status: 400, error: problem };
  if (definitions.some((d) => d.name === name)) return { status: 409, error: `you have a capability called ${name} already` };
  const definition = {
    id: randomUUID(),
    name,
    description,
    mcp_url: server.url,
    created_at: now(),
    source: { reference: server.reference, kind: server.kind, object: server.object },
  };
  definitions.push(definition);
  return { definition };
}

/** An offered server as the runtime lists it, with the name it's added under (`definitions::suggested_name`). */
function shownOffered(server) {
  const name = server.name
    .toLowerCase()
    .replace(/[^a-z0-9-]+/g, '-')
    .replace(/^[^a-z]+/, '')
    .slice(0, 32)
    .replace(/-+$/, '');
  return { ...server, ...(name && !RESERVED_NAMES.includes(name) ? { grant_as: name } : {}) };
}

/** The authorization server mock sign-ins go to (ADR 21). */
const MOCK_ISSUER = 'https://auth.example.com';
/** Sign-ins started and not yet back, by their state. */
const pendingSignIns = new Map();

/** How the user would sign in to a definition's server, as `GET /capabilities/{id}/oauth` finds it: one whose URL has
 * `oauth` in it takes OAuth, with CIMD, or with a client registered by hand when it has `manual` too. */
function oauthDiscovery(definition, origin) {
  const signIn = credentials.find((c) => c.kind === 'oauth' && c.config.definition === definition.id);
  const shown = { redirect_uri: `${origin}/oauth/callback`, ...(signIn ? { signed_in: signIn.id } : {}) };
  if (!definition.mcp_url.includes('oauth')) {
    return {
      ...shown,
      registration: 'none',
      scopes: [],
      why: `the server says nothing of how to sign in to it: its answer has no resource_metadata and there's no protected resource metadata at ${new URL(definition.mcp_url).origin}/.well-known/oauth-protected-resource`,
    };
  }
  const manual = definition.mcp_url.includes('manual');
  return {
    ...shown,
    resource: definition.mcp_url,
    issuer: MOCK_ISSUER,
    registration: manual ? 'none' : 'cimd',
    scopes: signIn?.config.scopes ?? ['files:read', 'offline_access'],
    ...(manual
      ? {
          why: `${MOCK_ISSUER} takes neither a client ID metadata document nor dynamic registration. Register a client with it, with the redirect URI ${origin}/oauth/callback, and give its ID (and secret) here`,
        }
      : {}),
  };
}

/** `GET /oauth/callback`: finishes a mock sign-in, as the runtime does, and goes back to Settings. */
function oauthCallback(res, url) {
  const pending = pendingSignIns.get(url.searchParams.get('state') ?? '');
  pendingSignIns.delete(url.searchParams.get('state') ?? '');
  const back = (query) => {
    res.writeHead(302, { location: `/settings?${new URLSearchParams(query)}` });
    res.end();
  };
  if (!pending) return back({ oauth: '', error: 'that sign-in is unknown, expired or already used: start it again' });
  const definition = definitions.find((d) => d.id === pending.definition);
  if (!definition) return back({ oauth: pending.definition, error: 'the capability is gone' });
  let signIn = credentials.find((c) => c.kind === 'oauth' && c.config.definition === definition.id);
  const config = {
    definition: definition.id,
    resource: definition.mcp_url,
    issuer: MOCK_ISSUER,
    client_id: pending.client?.client_id ?? 'http://localhost/oauth/client',
    registration: pending.client ? 'pre-registered' : 'cimd',
    scopes: pending.scopes,
    signed_in_at: now(),
  };
  if (signIn) signIn.config = config;
  else {
    signIn = { id: randomUUID(), kind: 'oauth', name: definition.name, config, default: false, created_at: now() };
    credentials.push(signIn);
  }
  definition.credential_id = signIn.id;
  return back({ oauth: definition.id, result: 'signed-in' });
}

/** The user's sign-ins that lapsed, for the dashboard's Needs you. */
function lapsedSignIns() {
  return credentials
    .filter((c) => c.kind === 'oauth' && c.config.signed_out)
    .flatMap((c) => {
      const definition = definitions.find((d) => d.id === c.config.definition && d.credential_id === c.id);
      return definition ? [{ credential: c.id, definition: definition.id, name: definition.name, signed_out: c.config.signed_out }] : [];
    });
}

function handleCapabilities(req, res, parts) {
  const method = req.method;
  if (parts.length === 3 && parts[2] === 'oauth') {
    const definition = definitions.find((d) => d.id === parts[1]);
    if (!definition) return json(res, 404, { error: 'not found' });
    const origin = `http://${req.headers.host}`;
    if (method === 'GET') return json(res, 200, oauthDiscovery(definition, origin));
    if (method === 'POST') {
      return readBody(req).then((body) => {
        const found = oauthDiscovery(definition, origin);
        if (!found.issuer) return json(res, 400, { error: found.why });
        if (found.registration === 'none' && !body.client?.client_id) return json(res, 400, { error: found.why });
        if (body.client && body.client.issuer !== found.issuer) {
          return json(res, 400, {
            error: `the client was registered with ${body.client.issuer}, and the server signs in at ${found.issuer} now: check the client and sign in again`,
          });
        }
        const state = randomUUID();
        pendingSignIns.set(state, { definition: definition.id, scopes: body.scopes ?? found.scopes, client: body.client });
        return json(res, 200, { authorize_url: `/_mock/authorize?state=${state}` });
      });
    }
  }
  if (parts.length === 1 && method === 'GET') return json(res, 200, definitions.map(shownDefinition));
  if (parts.length === 2 && parts[1] === 'offered' && method === 'GET') return json(res, 200, offered.map(shownOffered));
  if (parts.length === 2 && parts[1] === 'offered' && method === 'POST') {
    return readBody(req).then((body) => {
      const server = offered.find((o) => o.reference === body.reference);
      const problem = definitionProblem({ ...body, mcp_url: 'https://offered.invalid/' });
      if (problem) return json(res, 400, { error: problem });
      if (!server) return json(res, 404, { error: `no source offers ${body.reference}` });
      if (server.headers.length > 0) {
        const header = credentials.find((c) => c.id === body.credential_id)?.config.header;
        if (!server.headers.some((h) => h.toLowerCase() === String(header ?? '').toLowerCase())) {
          return json(res, 400, {
            error: `${server.name} takes ${server.headers.join(', ')}: give it a token credential whose header is one of them`,
          });
        }
      }
      if (definitions.some((d) => d.name === body.name)) return json(res, 409, { error: `you have a capability called ${body.name} already` });
      const definition = {
        id: randomUUID(),
        name: body.name,
        description: body.description.trim(),
        mcp_url: server.url,
        ...(body.credential_id ? { credential_id: body.credential_id } : {}),
        created_at: now(),
        source: { reference: server.reference, kind: server.kind, object: server.object },
      };
      definitions.push(definition);
      return json(res, 201, shownDefinition(definition));
    });
  }
  if (parts.length === 2 && method === 'PATCH') {
    return readBody(req).then((body) => {
      const definition = definitions.find((d) => d.id === parts[1]);
      if (!definition) return json(res, 404, { error: 'not found' });
      if (body.mcp_url !== undefined && definition.source) {
        return json(res, 409, { error: "its URL is its source's: it's served wherever that says" });
      }
      const problem = definitionProblem({
        name: definition.name,
        description: body.description ?? definition.description,
        mcp_url: body.mcp_url ?? (definition.source ? 'https://offered.invalid/' : definition.mcp_url),
        credential_id: body.credential_id,
      });
      if (problem) return json(res, 400, { error: problem });
      if (body.description !== undefined) definition.description = body.description.trim();
      if (body.mcp_url !== undefined) definition.mcp_url = body.mcp_url;
      if (body.credential_id === null) delete definition.credential_id;
      else if (body.credential_id !== undefined) definition.credential_id = body.credential_id;
      return json(res, 200, shownDefinition(definition));
    });
  }
  if (parts.length === 1 && method === 'POST') {
    return readBody(req).then((body) => {
      const problem = definitionProblem(body);
      if (problem) return json(res, 400, { error: problem });
      if (definitions.some((d) => d.name === body.name)) return json(res, 409, { error: `you already have a capability called ${body.name}` });
      const definition = {
        id: randomUUID(),
        name: body.name,
        description: body.description.trim(),
        mcp_url: body.mcp_url,
        ...(body.credential_id ? { credential_id: body.credential_id } : {}),
        created_at: now(),
      };
      definitions.push(definition);
      return json(res, 201, definition);
    });
  }
  if (parts.length === 2 && method === 'DELETE') {
    const index = definitions.findIndex((d) => d.id === parts[1]);
    if (index < 0) return json(res, 404, { error: 'not found' });
    definitions.splice(index, 1);
    res.writeHead(204).end();
    return;
  }
  return json(res, 404, { error: 'not found' });
}

/** Each `github-user` or `forgejo` credential's token, so it can be read again (`POST /credentials/{id}/refresh`). */
const tokenSecrets = new Map();
/** How many times each token has been read. */
const tokenReads = new Map();

/** What the runtime learns of a GitHub token from GitHub; a token with "soon" in it expires in three days. */
function inspectUserToken(secret) {
  const reads = (tokenReads.get(secret) ?? 0) + 1;
  tokenReads.set(secret, reads);
  if (secret.startsWith('ghp_')) return { error: "that's a classic token, which can't be narrowed to repositories; make a fine-grained one instead" };
  if (!secret.startsWith('github_pat_')) return { error: 'expected a fine-grained personal access token, which starts with github_pat_' };
  const days = secret.includes('soon') ? 3 : 60;
  return {
    config: {
      login: secret.includes('work') ? 'bo0tzz-work' : 'bo0tzz',
      expires_at: new Date(Date.now() + days * 24 * 3600_000).toISOString(),
      // A token with "widened" in it is given bo0tzz/fresh on GitHub after it's first read.
      repositories: ['bo0tzz/sloppod', 'bo0tzz/dotfiles', ...(secret.includes('widened') && reads > 1 ? ['bo0tzz/fresh'] : [])],
      // What the token can push to (#352). A token added before the runtime kept that (a secret with "older" in it)
      // has none, as the runtime's own credentials from before #352 do.
      ...(secret.includes('older') ? {} : { writable: ['bo0tzz/dotfiles'] }),
      more_repositories: secret.includes('many'),
    },
  };
}

/**
 * What the runtime learns of a Forgejo token (ADR 40). One with "limited" in it is for chosen repositories, so whose it
 * is and what it reaches has to be said; one with "refused" is refused; "widened" and "many" are as for GitHub's.
 */
function inspectForgejoToken(secret, { host, account, login, repositories = [] }) {
  const reads = (tokenReads.get(secret) ?? 0) + 1;
  tokenReads.set(secret, reads);
  if (secret.includes('refused')) return { error: `${host} refused the token: user does not exist [uid: 0, name: ]` };
  if (secret.includes('limited') && (!login || repositories.length === 0)) {
    return { error: `${host} doesn't let this token say whose it is (403), as one limited to chosen repositories can't: give its username and its repositories` };
  }
  const listed = repositories.length > 0;
  const own = listed ? repositories : ['forge/tools', 'forge/docs', ...(secret.includes('widened') && reads > 1 ? ['forge/fresh'] : [])];
  const whole = own.map((repo) => (repo.toLowerCase().startsWith(`${host}/`) ? repo : `${host}/${repo}`));
  const missing = whole.find((repo) => forgeHost(repo) !== host || repo.includes('missing'));
  if (missing) return { error: `the token doesn't reach ${missing}` };
  return {
    config: {
      host,
      account,
      login: login ?? (account === 'bot' ? 'sloppod-bot' : 'bo0tzz'),
      user_id: 7,
      version: '17.0.4',
      repositories: whole,
      writable: whole.filter((repo) => !repo.endsWith('/docs')),
      more_repositories: secret.includes('many'),
      listed,
      checked_at: now(),
    },
  };
}

/** The host of a Forgejo's address, or why it can't be one. */
function forgejoHost(address) {
  let url;
  try {
    url = new URL(String(address));
  } catch {
    return { error: "that isn't an address: give one like https://git.example.com" };
  }
  if (url.protocol !== 'https:' || url.port) return { error: 'a Forgejo is reached over https on its usual port' };
  if (url.hostname === 'github.com') return { error: "that's GitHub: add a GitHub App or a GitHub account instead" };
  return { host: url.hostname };
}

/** What a stored token's forge says of it now; for a Forgejo's, with what the user said of it kept. */
function inspectAgain(credential, secret, named) {
  if (credential.kind !== 'forgejo') return inspectUserToken(secret);
  const { host, account, login, listed } = credential.config;
  const repositories = named ?? (listed ? credential.config.repositories : []);
  return inspectForgejoToken(secret, { host, account, ...(repositories.length ? { login, repositories } : {}) });
}

function addCredential({ kind, name, config }) {
  // A GitHub App and a Forgejo show whether their webhook secret is set (#204, ADR 40).
  if (kind === 'github-app' || kind === 'forgejo') config = { ...config, webhook: config.webhook ?? false };
  const credential = {
    id: randomUUID(),
    kind,
    name,
    config,
    default: !credentials.some((c) => c.kind === kind),
    created_at: now(),
  };
  credentials.push(credential);
  return credential;
}

async function handleCredentials(req, res, parts) {
  const method = req.method;
  if (parts.length === 1 && method === 'GET') return json(res, 200, credentials);
  if (parts.length === 1 && method === 'POST') {
    const body = await readBody(req);
    const keys = CREDENTIAL_CONFIG[body.kind];
    if (!keys) return json(res, 400, { error: `unknown credential kind ${body.kind}` });
    if (!body.name?.trim() || !body.secret?.trim()) return json(res, 400, { error: 'name and secret are required' });
    const missing = keys.filter((key) => !body.config?.[key]);
    if (missing.length) return json(res, 400, { error: `missing config: ${missing.join(', ')}` });
    let config = Object.fromEntries(keys.map((key) => [key, String(body.config[key])]));
    // A token's header is optional: sent as that header, else as a bearer token.
    if (body.kind === 'token' && body.config?.header) {
      const header = String(body.config.header);
      if (!/^[A-Za-z0-9-]+$/.test(header)) return json(res, 400, { error: 'a header name is letters, digits and dashes' });
      config.header = header.toLowerCase();
    }
    // An endpoint's models come as one string of names, kept as a list.
    if (body.kind === 'endpoint') {
      const models = [...new Set(String(body.config.models).split(/[\s,]+/).filter(Boolean))];
      if (models.length === 0) return json(res, 400, { error: 'name at least one model the endpoint serves, e.g. qwen3-coder' });
      config = { url: String(body.config.url).replace(/\/+$/, ''), models };
    }
    if (body.kind === 'github-user') {
      const inspected = inspectUserToken(body.secret.trim());
      if (inspected.error) return json(res, 400, { error: inspected.error });
      config = inspected.config;
    }
    if (body.kind === 'forgejo') {
      const { account, login, repositories } = body.config;
      if (!['bot', 'personal'].includes(account)) return json(res, 400, { error: '`account` is bot or personal' });
      if (repositories !== undefined && !Array.isArray(repositories)) return json(res, 400, { error: '`repositories` is a list' });
      const { host, error } = forgejoHost(body.config.url);
      if (error) return json(res, 400, { error });
      const inspected = inspectForgejoToken(body.secret.trim(), { host, account, login, repositories });
      if (inspected.error) return json(res, 400, { error: inspected.error });
      config = inspected.config;
    }
    // A ChatGPT login's account is read from its auth.json, as the runtime does (other tests' secrets aren't one).
    if (body.kind === 'chatgpt') {
      try {
        config = { account_id: JSON.parse(body.secret).tokens.account_id };
      } catch {
        config = {};
      }
    }
    const added = addCredential({ kind: body.kind, name: body.name.trim(), config });
    if (isRepoToken(added)) tokenSecrets.set(added.id, body.secret.trim());
    return json(res, 201, added);
  }
  const credential = credentials.find((c) => c.id === parts[1]);
  if (!credential) return json(res, 404, { error: 'credential not found' });
  if (parts.length === 3 && parts[2] === 'default' && method === 'POST') {
    for (const c of credentials) if (c.kind === credential.kind) c.default = c === credential;
    return json(res, 200, credential);
  }
  if (parts.length === 3 && parts[2] === 'refresh' && method === 'POST') {
    if (!isRepoToken(credential)) return json(res, 404, { error: 'credential not found' });
    const body = await readBody(req);
    if (body.repositories !== undefined && credential.kind !== 'forgejo') {
      return json(res, 400, { error: "only a Forgejo token comes with the `repositories` it's for" });
    }
    const inspected = inspectAgain(credential, tokenSecrets.get(credential.id) ?? '', body.repositories);
    if (inspected.error) return json(res, 400, { error: inspected.error });
    credential.config = { ...inspected.config, ...(credential.kind === 'forgejo' ? { webhook: credential.config.webhook ?? false } : {}) };
    return json(res, 200, credential);
  }
  if (parts.length === 4 && parts[2] === 'resets' && parts[3] === 'use' && method === 'POST') {
    // As the runtime does: ChatGPT logins only; the answers set by `/_mock/reset-answers`, one per request, and each
    // request kept for `/_mock/reset-uses`. A `reset` takes one of the quota's resets and refills its windows.
    if (credential.kind !== 'chatgpt') return json(res, 400, { error: "only a ChatGPT login's resets can be used" });
    const body = await readBody(req);
    resetUses.push(body);
    const answer = resetAnswers.shift() ?? { outcome: 'reset', windows_reset: 1 };
    if (answer.status) return json(res, answer.status, { error: { message: answer.message ?? 'ChatGPT answered 503', code: 'upstream' } });
    let quota = quotas.find((q) => q.credential_id === credential.id) ?? null;
    if (quota && answer.outcome === 'reset') {
      const resets = (quota.banked_resets?.resets ?? []).filter((r) => r.id !== body.credit_id);
      const count = (quota.banked_resets?.count ?? 1) - 1;
      quota = {
        ...quota,
        limited: false,
        windows: quota.windows.map((w) => ({ ...w, utilization: 0, status: 'allowed' })),
        banked_resets: count > 0 ? { ...quota.banked_resets, count, resets } : null,
      };
      quotas = quotas.map((q) => (q.credential_id === credential.id ? quota : q));
    }
    return json(res, 200, { outcome: answer.outcome, windows_reset: answer.windows_reset ?? 0, quota });
  }
  if (parts.length === 3 && parts[2] === 'secret' && method === 'PUT') {
    // A new secret in place, which mends a refusal (refused credentials).
    if (credential.kind === 'oauth') return json(res, 400, { error: 'an oauth sign-in is renewed by signing in to its server again' });
    const body = await readBody(req);
    if (!String(body.secret ?? '').trim()) return json(res, 400, { error: 'a secret is required' });
    if (credential.kind === 'chatgpt') {
      let account;
      try {
        account = JSON.parse(body.secret).tokens.account_id;
      } catch {
        return json(res, 400, { error: 'paste the whole ~/.codex/auth.json from a `codex login` made just for sloppod' });
      }
      if (credential.config.account_id && account !== credential.config.account_id && !body.other_account) {
        return json(res, 409, { error: `this login is for another ChatGPT account (${account}) than ${credential.name}'s (${credential.config.account_id})` });
      }
      credential.config = { ...credential.config, account_id: account };
    }
    if (credential.kind === 'forgejo') {
      const inspected = inspectAgain(credential, body.secret.trim(), body.repositories);
      if (inspected.error) return json(res, 400, { error: inspected.error });
      if (inspected.config.login !== credential.config.login) return json(res, 400, { error: `this token is ${inspected.config.login}'s, not ${credential.config.login}'s` });
      credential.config = { ...inspected.config, webhook: credential.config.webhook ?? false };
      tokenSecrets.set(credential.id, body.secret.trim());
    }
    delete credential.rejected;
    return json(res, 200, credential);
  }
  if (parts.length === 3 && parts[2] === 'webhook-secret' && method === 'PUT') {
    if (credential.kind !== 'github-app' && credential.kind !== 'forgejo') return json(res, 404, { error: 'credential not found' });
    const body = await readBody(req);
    if (body.secret !== null && !String(body.secret ?? '').trim()) {
      return json(res, 400, { error: "a webhook secret can't be empty; send null to clear it" });
    }
    credential.config.webhook = body.secret !== null;
    return json(res, 200, credential);
  }
  if (parts.length === 2 && method === 'DELETE') {
    credentials.splice(credentials.indexOf(credential), 1);
    // A capability that named it keeps existing without it (the runtime's `on delete set null`).
    for (const definition of definitions) if (definition.credential_id === credential.id) delete definition.credential_id;
    // Assumed: deleting the default promotes the oldest remaining credential of that kind.
    const next = credentials.find((c) => c.kind === credential.kind);
    if (credential.default && next) next.default = true;
    res.writeHead(204).end();
    return;
  }
  return json(res, 404, { error: 'not found' });
}

// --- static files ---------------------------------------------------------------------------

const TYPES = {
  '.html': 'text/html; charset=utf-8',
  '.js': 'text/javascript',
  '.css': 'text/css',
  '.svg': 'image/svg+xml',
  '.png': 'image/png',
  '.json': 'application/json',
  '.webmanifest': 'application/manifest+json',
  '.wasm': 'application/wasm',
};

function serveStatic(res, url) {
  const root = path.resolve(args.static);
  let file = path.join(root, decodeURIComponent(url.pathname));
  if (!file.startsWith(root) || !fs.existsSync(file) || fs.statSync(file).isDirectory()) {
    // As the runtime does (crates/runtime/src/csp.rs): a missing build file is a 404, a page route gets the page.
    if (url.pathname.startsWith('/_app/')) {
      res.writeHead(404, { 'content-security-policy': contentSecurityPolicy(root) });
      return res.end();
    }
    file = path.join(root, 'index.html');
  }
  res.writeHead(200, {
    'content-type': TYPES[path.extname(file)] ?? 'application/octet-stream',
    'content-security-policy': contentSecurityPolicy(root),
  });
  fs.createReadStream(file).pipe(res);
}

/** The policy the runtime sends with the UI (crates/runtime/src/csp.rs), so the tests run under it: keep them in step. */
function contentSecurityPolicy(root) {
  const html = fs.readFileSync(path.join(root, 'index.html'), 'utf8');
  const hashes = [...html.matchAll(/<script(?![^>]*src=)[^>]*>([\s\S]*?)<\/script>/g)]
    .map(([, body]) => ` 'sha256-${createHash('sha256').update(body).digest('base64')}'`)
    .join('');
  return (
    `default-src 'self'; script-src 'self' 'wasm-unsafe-eval'${hashes}; style-src 'self' 'unsafe-inline'; img-src 'self' data: blob:; ` +
    "connect-src 'self'; form-action 'self'; frame-ancestors 'none'; base-uri 'self'; object-src 'none'; " +
    // The preview stand-in, as `frame-src 'self' https://*.<domain>` allows the preview hosts (ADR 34).
    `frame-src 'self' ${previewOrigin}`
  );
}

// --- seed data ------------------------------------------------------------------------------

async function seed() {
  const ago = (minutes) => new Date(Date.now() - minutes * 60_000).toISOString();
  addCredential({ kind: 'claude', name: 'Personal', config: {} });
  addCredential({ kind: 'github-app', name: 'sloppod-dev', config: { app_id: '1234567' } });
  rememberModels();

  // Seeded sessions skip the startup queue: their history is written directly.
  const seeded = (fields) => {
    const session = createSession(fields);
    session.queue = [];
    return session;
  };
  const reply = (session, text) =>
    session.emit({ sessionUpdate: 'agent_message_chunk', messageId: randomUUID(), content: { type: 'text', text } });

  const prompt = 'Reconnects hammer the runtime when it restarts. Add backoff to the ACP socket in sloppod.';
  const first = createSession({ prompt });
  first.queue = [];
  first.fast = true;
  first.alwaysAllow = true;
  await runTurn(first, prompt, { echo: false });
  first.fast = false;
  first.alwaysAllow = false;
  first.data.created_at = ago(95);
  first.data.updated_at = ago(12);
  first.data.active_at = ago(12);
  for (const proposal of proposals.values()) proposal.created_at = ago(13);

  const second = seeded({
    prompt: 'How does memini decide which namespace to read from?',
    repo: 'bo0tzz/memini',
    title: 'Summarise the namespace resolution rules',
  });
  second.emit({ sessionUpdate: 'compaction_update', compactionId: 'c1', status: 'in_progress' });
  second.emit({
    sessionUpdate: 'compaction_update',
    compactionId: 'c1',
    status: 'completed',
    summary: [
      {
        type: 'text',
        text: 'Explored `resolve.rs` and the namespace tests. The resolution order is: explicit pin, `MEMINI_NAMESPACE`, then the git remote.',
      },
    ],
  });
  reply(
    second,
    'It checks three things, in order:\n\n1. An explicit **pin** in the project config\n2. The `MEMINI_NAMESPACE` environment variable\n3. The `owner/repo` of the git remote\n\n| Source | Wins over |\n|---|---|\n| pin | everything |\n| env | git remote |',
  );
  second.data.phase = 'stopped';
  second.data.created_at = ago(60 * 26);
  second.data.updated_at = ago(60 * 24);
  second.data.active_at = ago(60 * 24);

  const third = seeded({ prompt: 'Bump kopium to 0.24 and regenerate the CRDs.', repo: 'bo0tzz/sloppod', title: 'Bump kopium to 0.24' });
  reply(third, 'On it. Updating `mise.toml` first.');
  third.data.phase = 'disconnected';
  third.data.created_at = ago(40);
  third.data.updated_at = ago(3);
  third.data.active_at = ago(3);
  setBoardPosts(third, {
    branches: [{ branch: third.data.branch, files: ['mise.toml', 'crates/runtime/src/crd.rs'], updated_at: ago(5) }],
  });

  const fourth = seeded({ prompt: 'What does park and wake mean for a session?', title: 'Park and wake' });
  reply(
    fourth,
    'A **parked** session has no pod: its state lives in the runtime until something wakes it, like a reply, a schedule or a webhook.',
  );
  fourth.data.phase = 'idle';
  const unknown = {
    id: randomUUID(),
    session_id: fourth.data.id,
    kind: 'kube.apply',
    status: 'pending',
    payload: { cluster: 'home', namespace: 'sloppod', manifests: ['deployment.yaml'] },
    created_at: ago(60 * 2),
  };
  proposals.set(unknown.id, unknown);
  fourth.data.created_at = ago(60 * 3);
  fourth.data.updated_at = ago(60 * 2);
  fourth.data.active_at = ago(60 * 2);
}

// --- server ---------------------------------------------------------------------------------

const DEFAULT_BUILD = { version: '0.0.1-main.1', build: '11396d515413b2bec5e7c052b06d5df78cc68052' };
/** What `/me` says the runtime is; `/_mock/build` changes it, as a deploy would. */
let runtimeBuild = DEFAULT_BUILD;

/** Set by `/_mock/drop-next-prompt`: drop the connection the next prompt arrives on, before or after taking it. */
let dropNextPrompt = null;
/** Set by `/_mock/drop-next-remove`: drop the connection right after the next queued message is taken back. */
let dropNextRemove = false;
/** Set by `/_mock/fail-next-prompt`: refuse the next prompt that isn't dropped, without taking it. */
let failNextPrompt = false;
/** What the user's sessions on endpoint models have spent (`GET /spend`, #461); set by `/_mock/spend`. */
let spend = { total: 0, keys: [] };

const server = http.createServer(async (req, res) => {
  const url = new URL(req.url ?? '/', 'http://localhost');
  try {
    if (url.pathname.startsWith('/api/')) return await handleApi(req, res, url);
    if (url.pathname === '/_mock/authorize' && req.method === 'GET') {
      // The authorization server a mock sign-in goes to: it says yes at once, and sends the browser back.
      const state = url.searchParams.get('state') ?? '';
      const back = new URLSearchParams({ code: 'mock-code', state, iss: MOCK_ISSUER });
      res.writeHead(302, { location: `/oauth/callback?${back}` });
      return res.end();
    }
    if (url.pathname === '/oauth/callback' && req.method === 'GET') return oauthCallback(res, url);
    if (url.pathname === '/_mock/previews' && req.method === 'POST') {
      // Whether the deployment has a preview domain: `?off=1` turns previews off, anything else on.
      previewsOff = url.searchParams.get('off') === '1';
      return json(res, 200, { previews: !previewsOff });
    }
    if (url.pathname === '/_mock/sign-out' && req.method === 'POST') {
      // A sign-in lapsed, as a refused refresh token marks it: `{definition, reason}`.
      const body = await readBody(req);
      const signIn = credentials.find((c) => c.kind === 'oauth' && c.config.definition === body.definition);
      if (!signIn) return json(res, 404, { error: 'not signed in' });
      signIn.config.signed_out = { at: now(), reason: body.reason ?? 'the authorization server refused its refresh token: invalid_grant' };
      return json(res, 200, signIn);
    }
    if (url.pathname === '/_mock/reject' && req.method === 'POST') {
      // A credential's provider refused it, as the runtime keeps that: `{credential, reason}`.
      const body = await readBody(req);
      const credential = credentials.find((c) => c.id === body.credential);
      if (!credential) return json(res, 404, { error: 'credential not found' });
      credential.rejected = { at: now(), reason: body.reason ?? 'the ChatGPT login was refused when refreshing it (401 Unauthorized)' };
      return json(res, 200, credential);
    }
    if (url.pathname === '/_mock/visit' && req.method === 'POST') {
      // When the user's last visit ended (#137): `{last_visit}`, null for none; they're seen now.
      const body = await readBody(req);
      visit.last_visit = body.last_visit ?? null;
      visit.seen_at = now();
      return json(res, 200, visit);
    }
    if (url.pathname === '/_mock/failure' && req.method === 'POST') {
      // A session failed, as `session_failures` keeps it: ?session=&title=&description=
      const session = sessions.get(url.searchParams.get('session') ?? '');
      if (!session) return json(res, 404, { error: 'session not found' });
      const description = url.searchParams.get('description') ?? undefined;
      failures.push({ session_id: session.data.id, title: url.searchParams.get('title') ?? 'The turn failed', description, at: now() });
      return json(res, 200, {});
    }
    if (url.pathname === '/_mock/change-request' && req.method === 'POST') {
      // A request for changes from before Reject carried line comments, answered by its agent: { proposal, note?,
      // comments, replies? }.
      const body = await readBody(req);
      const proposal = proposals.get(body.proposal ?? '');
      if (!proposal) return json(res, 404, { error: 'proposal not found' });
      const requests = changeRequests.get(proposal.id) ?? [];
      requests.push({
        id: randomUUID(),
        version: proposal.version ?? '',
        ...(body.note ? { note: body.note } : {}),
        comments: body.comments ?? [],
        requested_by: 'dev',
        created_at: now(),
        answered_at: now(),
        ...(body.replies ? { replies: body.replies } : {}),
      });
      changeRequests.set(proposal.id, requests);
      return json(res, 200, requests);
    }
    if (url.pathname === '/_mock/proposal' && req.method === 'POST') {
      // A proposal of a session in any state: { session, kind, status, payload, result?, error?, review?: {verdict, summary,
      // head_sha?, findings?}, diff?, commits? }.
      const body = await readBody(req);
      const session = sessions.get(body.session ?? '');
      if (!session) return json(res, 404, { error: 'session not found' });
      const decided = ['executed', 'failed', 'rejected', 'approved'].includes(body.status);
      const proposal = {
        id: randomUUID(),
        session_id: session.data.id,
        kind: body.kind,
        status: body.status,
        payload: body.payload,
        ...(body.result ? { result: body.result } : {}),
        ...(body.error ? { error: body.error } : {}),
        created_at: now(),
        ...(decided ? { decided_at: now(), decided_by: 'dev' } : {}),
        ...(body.diff ? { diff: body.diff, commits: body.commits ?? [] } : {}),
      };
      if (body.review) reviews.set(proposal.id, [{ round: 1, head_sha: sha(), findings: [], resolved: [], created_at: now(), finished_at: now(), ...body.review }]);
      proposals.set(proposal.id, proposal);
      broadcastProposal(proposal);
      session.broadcast();
      return json(res, 200, publicProposal(proposal));
    }
    if (url.pathname === '/_mock/proposal-moved' && req.method === 'POST') {
      // An undecided change follows a push to its branch: { proposal }, with a new head and version.
      const body = await readBody(req);
      const proposal = proposals.get(body.proposal ?? '');
      if (!proposal) return json(res, 404, { error: 'proposal not found' });
      proposal.payload = { ...proposal.payload, head_sha: sha() };
      proposal.version = sha();
      broadcastProposal(proposal);
      return json(res, 200, publicProposal(proposal));
    }
    if (url.pathname === '/_mock/progress' && req.method === 'POST') {
      // What an approved proposal being carried out waits on, as the runtime tells it: { id, note, until? }.
      const body = await readBody(req);
      const proposal = proposals.get(body.id ?? '');
      if (!proposal || proposal.status !== 'approved') return json(res, 409, { error: 'no approved proposal by that id' });
      proposal.progress = { note: body.note, at: now(), ...(body.until ? { until: body.until } : {}) };
      broadcastProposal(proposal);
      return json(res, 200, publicProposal(proposal));
    }
    if (url.pathname === '/_mock/carried' && req.method === 'POST') {
      // An approved proposal carried out, as the runtime tells it: { id, status, result?, error? }; what it waited on goes.
      const body = await readBody(req);
      const proposal = proposals.get(body.id ?? '');
      if (!proposal || proposal.status !== 'approved') return json(res, 409, { error: 'no approved proposal by that id' });
      Object.assign(proposal, { status: body.status, result: body.result, error: body.error });
      delete proposal.progress;
      broadcastProposal(proposal);
      return json(res, 200, publicProposal(proposal));
    }
    if (url.pathname === '/_mock/wrap-up' && req.method === 'POST') {
      // A session wraps its item up, as `update_work`'s `wrap_up` does: { item, session, note, branch? }.
      const body = await readBody(req);
      try {
        return json(res, 200, wrapUp(body.item, body));
      } catch (e) {
        if (Array.isArray(e)) return json(res, e[0], { error: e[1] });
        throw e;
      }
    }
    if (url.pathname === '/_mock/nothing-ready' && req.method === 'POST') {
      // A pass of the run going on a graph finds nothing it may start: { graph, end? }, `end` once it's stuck too long.
      const body = await readBody(req);
      try {
        return json(res, 200, autopilotNothingReady(body.graph, body));
      } catch (e) {
        if (Array.isArray(e)) return json(res, e[0], { error: e[1] });
        throw e;
      }
    }
    if (url.pathname === '/_mock/autopilot-run' && req.method === 'POST') {
      // What the runtime's passes made of the run going on a graph: { graph, sessions?, pace? }.
      const body = await readBody(req);
      try {
        return json(res, 200, autopilotSet(body.graph, body));
      } catch (e) {
        if (Array.isArray(e)) return json(res, e[0], { error: e[1] });
        throw e;
      }
    }
    if (url.pathname === '/_mock/autopilot-past' && req.method === 'POST') {
      // A run that has stopped, with what it started and kept (#137): see `autopilotPast`.
      return json(res, 200, autopilotPast(await readBody(req)));
    }
    if (url.pathname === '/_mock/costs' && req.method === 'POST') {
      // What a graph's items cost, as the runtime reads them: { graph, ...WorkCosts }.
      const { graph, ...costs } = await readBody(req);
      return json(res, 200, setCosts(graph, costs));
    }
    if (url.pathname === '/_mock/inbox' && req.method === 'POST') {
      // The sweep filing open issues into a graph's Inbox (#611): { graph, titles }.
      const { graph, titles } = await readBody(req);
      return json(res, 200, sweepIntoInbox(graph, titles));
    }
    if (url.pathname === '/_mock/groomers-done' && req.method === 'POST') {
      groomersDone();
      return json(res, 200, {});
    }
    if (url.pathname === '/_mock/spend' && req.method === 'POST') {
      spend = await readBody(req);
      // As the runtime tells the owner's connections that their spend changed, for them to read it again.
      for (const conn of connections) conn.notify('_sloppod/spend', {});
      return json(res, 200, {});
    }
    if (url.pathname === '/_mock/suggestions' && req.method === 'POST') {
      suggested = { recheck_at: null, ...(await readBody(req)) };
      return json(res, 200, {});
    }
    if (url.pathname === '/_mock/reset-answers' && req.method === 'POST') {
      resetAnswers = await readBody(req);
      resetUses = [];
      return json(res, 200, {});
    }
    if (url.pathname === '/_mock/reset-uses' && req.method === 'GET') return json(res, 200, resetUses);
    if (url.pathname === '/_mock/quotas' && req.method === 'POST') {
      const before = quotas;
      quotas = await readBody(req);
      // As the runtime pushes each change to the owner's connections; one that's down gets them on reconnecting.
      const changed = quotas.filter((q) => JSON.stringify(q) !== JSON.stringify(before.find((b) => b.credential_id === q.credential_id)));
      const gone = before.filter((b) => !quotas.some((q) => q.credential_id === b.credential_id));
      for (const conn of connections) {
        for (const quota of changed) conn.notify('_sloppod/quota', { credentialId: quota.credential_id, quota });
        for (const quota of gone) conn.notify('_sloppod/quota', { credentialId: quota.credential_id, quota: null });
      }
      return json(res, 200, {});
    }
    if (url.pathname === '/_mock/slow-proposals' && req.method === 'POST') {
      proposalDetailDelay = Number(url.searchParams.get('ms') ?? 0);
      return json(res, 200, {});
    }
    if (url.pathname === '/_mock/slow-settings' && req.method === 'POST') {
      // The next settings change waits `?ms=`, as a slow runtime does, so a UI can be seen mid-save (#370).
      settingsDelay = Number(url.searchParams.get('ms') ?? 0);
      return json(res, 200, {});
    }
    if (url.pathname === '/_mock/models' && req.method === 'POST') {
      // `?offered=0` forgets the models the agent offered, as before a user's first session; otherwise they're back.
      if (url.searchParams.get('offered') === '0') settings.models = [];
      else rememberModels();
      return json(res, 200, settings);
    }
    if (url.pathname === '/_mock/forget-timezone' && req.method === 'POST') {
      settings.timezone = null;
      return json(res, 200, {});
    }
    if (url.pathname === '/_mock/fail-next-upload' && req.method === 'POST') {
      failNextUpload = true;
      return json(res, 200, { failNextUpload });
    }
    if (url.pathname === '/_mock/fail-next-prompt' && req.method === 'POST') {
      failNextPrompt = true;
      return json(res, 200, { failNextPrompt });
    }
    if (url.pathname === '/_mock/offered' && req.method === 'POST') {
      const server = offered.find((o) => o.reference === url.searchParams.get('reference'));
      if (!server) return json(res, 404, { error: 'no such offered server' });
      server.available = url.searchParams.get('available') === 'true';
      return json(res, 200, server);
    }
    if (url.pathname === '/_mock/drop-next-remove' && req.method === 'POST') {
      dropNextRemove = true;
      return json(res, 200, { dropNextRemove });
    }
    if (url.pathname === '/_mock/drop-next-prompt' && req.method === 'POST') {
      dropNextPrompt = url.searchParams.get('when') === 'after' ? 'after' : 'before';
      return json(res, 200, { dropNextPrompt });
    }
    if (url.pathname === '/_mock/wait' && req.method === 'POST') {
      // The agent sets a wait (`wait_for`, #72); `wakes` sets how many times waits woke the session.
      const session = sessions.get(url.searchParams.get('session') ?? '');
      if (!session) return json(res, 404, { error: 'no such session' });
      const body = await readBody(req);
      if (body.wakes !== undefined) session.data.condition_wakes = body.wakes;
      if (body.reason) {
        const wait = { id: randomUUID(), session_id: session.data.id, reason: body.reason, until: body.until, events: body.events ?? [], created_at: now(), check: body.check };
        waits.set(wait.id, wait);
      }
      session.broadcast();
      return json(res, 200, {});
    }
    if (url.pathname === '/_mock/unverify-history' && req.method === 'POST') {
      // A session from before its repositories were tracked (#506).
      const session = sessions.get(url.searchParams.get('session') ?? '');
      if (!session) return json(res, 404, { error: 'no such session' });
      session.data.history_unverified = true;
      session.broadcast();
      return json(res, 200, {});
    }
    if (url.pathname === '/_mock/hold-steers' && req.method === 'POST') {
      // The agent doesn't take steers until `/_mock/take-steers`, as one that's stuck or starved.
      const session = sessions.get(url.searchParams.get('session') ?? '');
      if (!session) return json(res, 404, { error: 'no such session' });
      session.holdSteers = true;
      return json(res, 200, {});
    }
    if (url.pathname === '/_mock/take-steers' && req.method === 'POST') {
      const session = sessions.get(url.searchParams.get('session') ?? '');
      if (!session) return json(res, 404, { error: 'no such session' });
      session.holdSteers = false;
      for (const message of steeringList(session).splice(0)) message.deliver();
      broadcastQueue(session);
      return json(res, 200, {});
    }
    if (url.pathname === '/_mock/queue-image' && req.method === 'POST') {
      // A message with an image waiting behind the running turn, as another client could send.
      const session = sessions.get(url.searchParams.get('session') ?? '');
      if (!session) return json(res, 404, { error: 'no such session' });
      const prompt = [
        { type: 'text', text: 'Look at this' },
        { type: 'image', mimeType: 'image/png', data: 'iVBORw0KGgo=' },
      ];
      waitingList(session).push({ id: randomUUID(), text: 'Look at this', prompt, resolve: () => {}, reject: () => {} });
      broadcastQueue(session);
      return json(res, 200, {});
    }
    if (url.pathname === '/_mock/elicit' && req.method === 'POST') {
      // An MCP server's question, as the agent forwards it over ACP (#481): blocking, so the session waits and the
      // agent's turn is held. `?mode=form|url`, `?server=`, `?message=`, `?link=`, and `?id=` for the server's own
      // `elicitationId` (which two servers may share); the answer is kept for `/_mock/answers`, which is how a test
      // sees what reached the agent.
      const session = sessions.get(url.searchParams.get('session') ?? '');
      if (!session) return json(res, 404, { error: 'no such session' });
      // `?server=-` is a question the runtime couldn't tell a server for, so the card stays generic.
      const server = url.searchParams.get('server') || 'docs';
      const named = server !== '-';
      const message = url.searchParams.get('message') ?? `${named ? server : 'A tool'} needs to know which environment to read.`;
      const mode = url.searchParams.get('mode') === 'url' ? 'url' : 'form';
      // As the runtime adds it: an id of the request's own, sloppod's, unique in the session, and which server asked.
      const sloppod = { cardId: randomUUID(), ...(named ? { server } : {}) };
      // The tool call the question belongs to, which is also how the runtime knows which server asked.
      const toolCallId = randomUUID();
      session.emit({
        sessionUpdate: 'tool_call',
        toolCallId,
        title: named ? `mcp__${server}__search` : 'search the docs',
        kind: 'other',
        status: 'in_progress',
        ...(named ? { rawInput: { server, tool: 'search', arguments: {} } } : {}),
        ...(named ? { _meta: { claudeCode: { mcpServer: { name: server } } } } : {}),
      });
      const params =
        mode === 'url'
          ? {
              sessionId: session.data.id,
              mode,
              message,
              url: url.searchParams.get('link') ?? 'https://docs.example.com/oauth/authorize?state=abc123',
              elicitationId: url.searchParams.get('id') ?? randomUUID(),
              _meta: { sloppod },
            }
          : {
              sessionId: session.data.id,
              mode,
              message,
              requestedSchema: {
                type: 'object',
                properties: {
                  question_0: {
                    type: 'string',
                    title: 'Environment',
                    oneOf: [
                      { const: 'staging', title: 'staging' },
                      { const: 'production', title: 'production' },
                    ],
                  },
                  question_0_custom: { type: 'string', title: 'Other', description: 'Or type it yourself.' },
                },
              },
              _meta: { sloppod },
            };
      void requestFromUser(session, { method: 'elicitation/create', params, cancelled: { action: 'cancel' } }).then((result) => {
        session.emit({ sessionUpdate: 'tool_call_update', toolCallId, status: 'completed' });
        answers.push({ server, mode, question: message, result });
        session.setPhase('idle');
      });
      return json(res, 200, {});
    }
    if (url.pathname === '/_mock/ask' && req.method === 'POST') {
      // An `ask_user` question in a session, as the agent's own tool asks one: a form elicitation like a server's, but
      // the agent doesn't wait on it (#481).
      const session = sessions.get(url.searchParams.get('session') ?? '');
      if (!session) return json(res, 404, { error: 'no such session' });
      void requestFromUser(session, {
        method: 'elicitation/create',
        params: { ...questionsToElicitation([QUESTIONS[0]], session.data.id), _meta: { sloppod: { questionId: randomUUID() } } },
        blocking: false,
        cancelled: { action: 'cancel' },
      });
      return json(res, 200, {});
    }
    if (url.pathname === '/_mock/complete' && req.method === 'POST') {
      // The MCP server itself finished a URL elicitation (#481): the agent passes that on, and the runtime, as here,
      // closes the card for every UI, answers the request the agent still holds as accepted — the user did complete
      // the flow, through the link — and says so in the chat. `?id=` names the elicitation.
      const session = sessions.get(url.searchParams.get('session') ?? '');
      if (!session) return json(res, 404, { error: 'no such session' });
      const elicitationId = url.searchParams.get('id') ?? 'login';
      const open = [...session.pending.values()].filter((asking) => asking.params.elicitationId === elicitationId);
      // The id is the server's to choose and the notification says nothing else: while two open questions answer to
      // it, neither is settled — the runtime leaves them to the user, and so does this (#481).
      if (open.length > 1) return json(res, 409, { error: 'two open questions share that id' });
      const pending = open[0];
      if (!pending) return json(res, 404, { error: 'no such open elicitation' });
      session.emit({
        sessionUpdate: 'notice',
        severity: 'info',
        title: 'Link completed',
        description: 'The server finished what it asked for through the link.',
      });
      resolvePending(session, pending, { action: 'accept' });
      return json(res, 200, {});
    }
    // What the mock agent has been answered with, oldest first: `{server, mode, question, result}` (#481).
    if (url.pathname === '/_mock/answers') {
      const given = answers;
      if (req.method === 'DELETE') answers = [];
      return json(res, 200, given);
    }
    if (url.pathname === '/_mock/say' && req.method === 'POST') {
      // More output in every session, as if its agent carried on; with `session`, in that one only, and with `count`,
      // that many messages, each numbered after `text` (`Part 7`), for a run longer than a page of history.
      const text = url.searchParams.get('text') ?? '';
      const count = Number(url.searchParams.get('count') ?? 1);
      const only = sessions.get(url.searchParams.get('session') ?? '');
      for (const session of only ? [only] : sessions.values()) {
        for (let i = 0; i < count; i++) {
          session.emit({
            sessionUpdate: 'agent_message_chunk',
            content: { type: 'text', text: count > 1 ? `${text} ${i}` : text },
            messageId: randomUUID(),
          });
        }
      }
      return json(res, 200, {});
    }
    if (url.pathname === '/_mock/pull' && req.method === 'POST') {
      // What the runtime last saw of a pull request: ?repo=o/r&number=9&state=open&checks=failure&failing=check,lint
      const { searchParams } = url;
      const state = { state: searchParams.get('state') ?? 'open' };
      pullSeenAt.set(`${searchParams.get('repo').toLowerCase()}#${searchParams.get('number')}`, now());
      if (searchParams.get('checks')) state.checks = searchParams.get('checks');
      if (searchParams.get('failing')) state.failing = searchParams.get('failing').split(',');
      pullStates.set(`${searchParams.get('repo').toLowerCase()}#${searchParams.get('number')}`, state);
      return json(res, 200, {});
    }
    if (url.pathname === '/_mock/update' && req.method === 'POST') {
      // Any session update, as the agent might send it, in every session (or in `?session=`): the body is the update.
      const update = await readBody(req);
      const only = sessions.get(url.searchParams.get('session') ?? '');
      // `?at=` says when it was recorded.
      for (const session of only ? [only] : sessions.values()) session.emit(update, url.searchParams.get('at') ?? undefined);
      return json(res, 200, {});
    }
    if (url.pathname === '/_mock/spawn' && req.method === 'POST') {
      // A sub-session of `parent`, as if its agent called spawn_session.
      const parent = sessions.get(url.searchParams.get('parent') ?? '');
      if (!parent) return json(res, 404, { error: 'no such session' });
      const task = url.searchParams.get('task') ?? 'A sub-task';
      const child = createSession({ prompt: task, repo: parent.data.repo ?? undefined, title: task, parent: parent.data.id });
      return json(res, 200, child.data);
    }
    if (url.pathname === '/_mock/unmeasured' && req.method === 'POST') {
      // Parked before sessions said how much they use: a work session, and a reviewer.
      const made = ['work', 'review'].map((kind) => {
        const at = now();
        const session = new MockSession({
          id: randomUUID(),
          title: kind === 'work' ? 'Parked long ago' : 'Review: an old change',
          repo: 'bo0tzz/sloppod',
          branch: null,
          grants: [],
          phase: 'parked',
          agent: kind === 'work' ? 'claude-code' : 'codex',
          kind,
          review: 'off',
          created_at: at,
          updated_at: at,
          active_at: at,
        });
        sessions.set(session.data.id, session);
        return session.data.id;
      });
      return json(res, 200, made);
    }
    if (url.pathname === '/_mock/notice' && req.method === 'POST') {
      // A notice in every session, folded under `summary` if given, as a message from another session is.
      const text = url.searchParams.get('text') ?? '';
      const summary = url.searchParams.get('summary');
      for (const session of sessions.values()) echoUser(session, text, { notice: true, summary });
      return json(res, 200, {});
    }
    if (url.pathname === '/_mock/build' && req.method === 'POST') {
      // `?version=…&build=…`; without either, back to the default.
      const version = url.searchParams.get('version');
      const build = url.searchParams.get('build');
      runtimeBuild = version || build ? { version, build } : DEFAULT_BUILD;
      return json(res, 200, runtimeBuild);
    }
    if (url.pathname === '/_mock/limit' && req.method === 'POST') {
      // Every session hits the usage limit, carrying on in `?minutes=` minutes; `0` ends the wait.
      const minutes = Number(url.searchParams.get('minutes') ?? 90);
      for (const session of sessions.values()) {
        if (minutes > 0) session.data.limited_until = new Date(Date.now() + minutes * 60_000).toISOString();
        else delete session.data.limited_until;
        session.broadcast();
      }
      return json(res, 200, {});
    }
    if (url.pathname === '/_mock/tools-problem' && req.method === 'POST') {
      // The session `?session=` started without its repository's tools, for `?problem=`; without one, a start
      // installed them.
      const session = sessions.get(url.searchParams.get('session'));
      if (!session) return json(res, 404, { error: 'no such session' });
      const problem = url.searchParams.get('problem');
      if (problem) session.data.tools_problem = problem;
      else delete session.data.tools_problem;
      session.broadcast();
      return json(res, 200, {});
    }
    if (url.pathname === '/_mock/propose-on-load' && req.method === 'POST') {
      let served = () => {};
      const fetched = new Promise((resolve) => (served = resolve));
      proposeOnLoad = { fetched, served, used: false };
      return json(res, 200, {});
    }
    if (url.pathname === '/_mock/fail-loads' && req.method === 'POST') {
      failLoadsUntil = Date.now() + Number(url.searchParams.get('for') ?? 0);
      return json(res, 200, {});
    }
    // The loads so far, oldest first: `{session, after, resumed, updates}`; `DELETE` starts over (#449).
    if (url.pathname === '/_mock/loads') {
      const seen = loads;
      if (req.method === 'DELETE') loads = [];
      return json(res, 200, seen);
    }
    // A highlight appears in an existing session with nothing else happening in it: it asks for the user, and no turn runs.
    if (url.pathname === '/_mock/highlight' && req.method === 'POST') {
      const session = sessions.get(url.searchParams.get('session') ?? '');
      if (!session) return json(res, 404, { error: 'session not found' });
      return json(res, 200, createHighlight(session, url.searchParams.get('text') ?? 'Look at this'));
    }
    // Sets a session's branch, pull request and plan posts on a board (ADR 33): { repo?, branches, pull_requests, plans }.
    if (url.pathname === '/_mock/board' && req.method === 'POST') {
      const session = sessions.get(url.searchParams.get('session') ?? '');
      if (!session) return json(res, 404, { error: 'session not found' });
      setBoardPosts(session, await readBody(req));
      return json(res, 200, {});
    }
    // Puts a session in a phase, as if its agent were there: for tests of lists of sessions.
    if (url.pathname === '/_mock/phase' && req.method === 'POST') {
      const session = sessions.get(url.searchParams.get('session') ?? '');
      if (!session) return json(res, 404, { error: 'session not found' });
      session.setPhase(url.searchParams.get('phase') ?? 'idle');
      return json(res, 200, session.data);
    }
    // The agent sets the session's status (`set_status`, ADR 35): `text`, and `at` for when.
    if (url.pathname === '/_mock/status' && req.method === 'POST') {
      const session = sessions.get(url.searchParams.get('session') ?? '');
      if (!session) return json(res, 404, { error: 'session not found' });
      session.data.status = { text: url.searchParams.get('text') ?? '', at: url.searchParams.get('at') ?? now() };
      session.broadcast();
      return json(res, 200, session.data);
    }
    // The session's running turn has had no word from its agent for `minutes` (`heard_at`), as a stalled one hasn't;
    // `commands` is how many of its commands run meanwhile.
    if (url.pathname === '/_mock/quiet' && req.method === 'POST') {
      const session = sessions.get(url.searchParams.get('session') ?? '');
      if (!session) return json(res, 404, { error: 'session not found' });
      const minutes = Number(url.searchParams.get('minutes') ?? '0');
      session.data.phase = 'working';
      session.data.heard_at = new Date(Date.now() - minutes * 60_000).toISOString();
      session.data.commands = Number(url.searchParams.get('commands') ?? '0');
      session.broadcast();
      return json(res, 200, session.data);
    }
    // Puts a session on an endpoint's model (#461), with the grant that goes with it: `endpoint:<location>:<model>`,
    // the location a credential's id (the grant names it) or an operator's LiteLLM proxy (it doesn't).
    if (url.pathname === '/_mock/endpoint-model' && req.method === 'POST') {
      const session = sessions.get(url.searchParams.get('session') ?? '');
      if (!session) return json(res, 404, { error: 'session not found' });
      const [, location, ...model] = (url.searchParams.get('model') ?? '').split(':');
      const owned = /^[0-9a-f-]{36}$/.test(location);
      session.data.model = `endpoint:${location}:${model.join(':')}`;
      session.data.grants = session.data.grants.filter((grant) => grant.capability !== 'endpoint');
      session.data.grants.push({
        id: randomUUID(),
        capability: 'endpoint',
        params: { location, model: model.join(':'), ...(owned ? { credentials: [location] } : {}) },
        created_at: now(),
      });
      session.broadcast();
      return json(res, 200, session.data);
    }
    // Settles a session (#509), as the runtime does once every pull request it opened has merged or closed, or, with
    // a `summary`, once it declared itself done.
    if (url.pathname === '/_mock/settle' && req.method === 'POST') {
      const session = sessions.get(url.searchParams.get('session') ?? '');
      if (!session) return json(res, 404, { error: 'session not found' });
      session.data.settled_at = now();
      // Its status said what it was doing; a settled session is done (ADR 35).
      delete session.data.status;
      const summary = url.searchParams.get('summary');
      if (summary) session.data.finished = { at: now(), summary };
      session.setPhase('parked');
      return json(res, 200, session.data);
    }
    // The agent declares the session done (`finish_session`) with a `summary`; it settles later, if at all.
    if (url.pathname === '/_mock/finish' && req.method === 'POST') {
      const session = sessions.get(url.searchParams.get('session') ?? '');
      if (!session) return json(res, 404, { error: 'session not found' });
      session.data.finished = { at: now(), summary: url.searchParams.get('summary') ?? 'Done' };
      // Its summary takes its status's place.
      delete session.data.status;
      session.broadcast();
      return json(res, 200, session.data);
    }
    // What the session's supervisor last said of its checkouts (ADR 25): `unpushed` checkouts with work not pushed.
    if (url.pathname === '/_mock/checkouts' && req.method === 'POST') {
      const session = sessions.get(url.searchParams.get('session') ?? '');
      if (!session) return json(res, 404, { error: 'session not found' });
      const unpushed = Number(url.searchParams.get('unpushed') ?? 0);
      session.data.unpushed_work = unpushed ? [{ path: 'repo', head: 'abc123', uncommitted: true, unpushed }] : [];
      session.broadcast();
      return json(res, 200, session.data);
    }
    if (url.pathname === '/_mock/fail-history' && req.method === 'POST') {
      failHistory = true;
      return json(res, 200, {});
    }
    if (url.pathname === '/_mock/hold-history' && req.method === 'POST') {
      let release = () => {};
      const held = new Promise((resolve) => (release = resolve));
      holdHistory = { held, release, taken: false };
      return json(res, 200, {});
    }
    if (url.pathname === '/_mock/release-history' && req.method === 'POST') {
      holdHistory?.release();
      return json(res, 200, {});
    }
    if (url.pathname === '/_mock/history-page' && req.method === 'POST') {
      // Without `size`, back to the default.
      historyPage = Number(url.searchParams.get('size') ?? HISTORY_PAGE);
      return json(res, 200, {});
    }
    if (url.pathname === '/_mock/slow-loads' && req.method === 'POST') {
      slowLoadsUntil = Date.now() + Number(url.searchParams.get('for') ?? 0);
      return json(res, 200, {});
    }
    if (url.pathname === '/_mock/drop' && req.method === 'POST') {
      // With `?for=<ms>`, new connections are refused that long, so a UI stays disconnected for a while.
      refuseConnectionsUntil = Date.now() + Number(url.searchParams.get('for') ?? 0);
      slowSessionsUntil = Date.now() + Number(url.searchParams.get('slow') ?? 0);
      slowLoadsUntil = Date.now() + Number(url.searchParams.get('slowload') ?? 0);
      for (const conn of connections) conn.ws.terminate();
      return json(res, 200, { dropped: connections.size });
    }
    if (args.static) return serveStatic(res, url);
    json(res, 404, { error: 'not found' });
  } catch (error) {
    console.error(error);
    json(res, 500, { error: String(error) });
  }
});

/**
 * Set by `/_mock/propose-on-load`: the next `session/load` waits until the UI's REST fetch of the session's proposals
 * has been answered, then makes a proposal, and only then subscribes the connection, so the proposal reaches the UI
 * only if it fetches again once subscribed (#423).
 */
let proposeOnLoad = null;
/** Set by `/_mock/drop?for=<ms>`: until then, UIs can't connect. */
let refuseConnectionsUntil = 0;
/** Set by `/_mock/drop?slow=<ms>`: until then, reading a session waits, as a slow runtime's REST does. */
let slowSessionsUntil = 0;
/** Set by `/_mock/slow-proposals?ms=<ms>`: how long reading a proposal's detail takes, as a slow GitHub's diff does. */
let proposalDetailDelay = 0;
/** Set by `/_mock/slow-settings?ms=<ms>`: how long one settings change takes, as a slow runtime's does (#370). */
let settingsDelay = 0;
let slowLoadsUntil = 0;
let failLoadsUntil = 0;
/** What the mock agent has been answered with, oldest first: an MCP server's question and the answer it got (#481). */
let answers = [];
/** Every `session/load`, oldest first: what it resumed from and how much it replayed (#449). */
let loads = [];
/** Set by `/_mock/fail-history`: the next ask for an older page of history fails, as a runtime that can't read it does. */
let failHistory = false;
/** Set by `/_mock/hold-history`: the next ask for an older page waits for `/_mock/release-history`. */
let holdHistory = null;

const wss = new WebSocketServer({ noServer: true });
server.on('upgrade', (req, socket, head) => {
  if (new URL(req.url ?? '/', 'http://localhost').pathname !== '/acp' || Date.now() < refuseConnectionsUntil) {
    socket.destroy();
    return;
  }
  wss.handleUpgrade(req, socket, head, (ws) => {
    const conn = new Connection(ws);
    connections.add(conn);
    ws.on('message', (raw) => {
      let message;
      try {
        message = JSON.parse(String(raw));
      } catch {
        conn.error(null, -32700, 'Parse error');
        return;
      }
      if (message.method) {
        handleCall(conn, message);
      } else if (message.id !== undefined) {
        const callback = conn.awaiting.get(message.id);
        conn.awaiting.delete(message.id);
        callback?.(message);
      }
    });
    ws.on('close', () => {
      connections.delete(conn);
      for (const id of conn.loaded) {
        const session = sessions.get(id);
        if (!session) continue;
        session.subscribers.delete(conn);
        for (const pending of session.pending.values()) pending.requests.delete(conn);
      }
    });
  });
});

if (!args['no-seed']) await seed();
/** The stand-in preview origin (`mock/previews.mjs`): another origin, as the preview domain's hosts are. */
const previewOrigin = await startPreviewHost({ files: shownFiles, bytes: shownBytes, deleted: shownDeleted, snapshots });
// Playwright's `page.request` keeps idle sockets with no timeout of its own, so a request sent as the server closed one idle
// for its keep-alive timeout fails with ECONNRESET instead of being retried; with no server timeout, only the client closes them.
server.keepAliveTimeout = 0;
server.listen(Number(args.port), () => {
  // The port it got, which `--port 0` leaves to the system: the end-to-end tests read it from this line.
  console.log(`mock sloppod runtime on http://localhost:${server.address().port}${args.static ? ` serving ${args.static}` : ''}`);
});
