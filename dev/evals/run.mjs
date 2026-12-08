#!/usr/bin/env node
// Runs the evals (#447): each case several times on a cheap model, against the live texts that
// `writes_the_texts_for_the_evals` (crates/runtime/src/evals.rs) renders, and reports each case's pass rate against
// the stored baseline. `mise run evals` renders the texts and runs this; see README.md.
//
// Judge cases run as the runtime's judgements do (ADR 26): a one-shot `claude -p`, so on the account Claude Code is
// logged in with. Agent cases need transcripts and tools Claude Code can't be handed, so they call the Messages API
// themselves, which takes an API key (`ANTHROPIC_API_KEY`): ADR 26 rules out shaping requests on a subscription's
// credentials to pass as Claude Code. Without a key they're skipped.

import { spawn } from 'node:child_process';
import { mkdtempSync, readFileSync, readdirSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { dirname, join } from 'node:path';
import { fileURLToPath } from 'node:url';
import { parseArgs } from 'node:util';

import { baselineRefusal, judgeReply, scoreAgent } from './score.mjs';

const here = dirname(fileURLToPath(import.meta.url));
const { values: args } = parseArgs({
  options: {
    texts: { type: 'string', default: process.env.SLOPPOD_EVAL_TEXTS },
    model: { type: 'string', default: 'claude-haiku-5-5' },
    'judge-model': { type: 'string' },
    'sim-model': { type: 'string', default: 'claude-haiku-5-5' },
    runs: { type: 'string', default: '5' },
    only: { type: 'string' },
    concurrency: { type: 'string', default: '4' },
    'save-baseline': { type: 'boolean', default: false },
    verbose: { type: 'boolean', short: 'v', default: false },
  },
});
if (!args.texts) throw new Error('--texts or SLOPPOD_EVAL_TEXTS names the rendered texts');
const texts = JSON.parse(readFileSync(args.texts, 'utf8'));
const runs = Number(args.runs);
const judgeModel = args['judge-model'] ?? texts.judge_model;

const cases = readdirSync(join(here, 'cases'))
  .filter((f) => f.endsWith('.json'))
  .sort()
  .flatMap((f) => JSON.parse(readFileSync(join(here, 'cases', f), 'utf8')))
  .filter((c) => !args.only || c.id.includes(args.only));

const API = (process.env.ANTHROPIC_BASE_URL ?? 'https://api.anthropic.com').replace(/\/$/, '');
const KEY = process.env.ANTHROPIC_API_KEY;
const PREFIX = 'mcp__sloppod__';
// Stand-ins for Claude Code's own tools, which the cases' transcripts use.
const BUILTIN = [
  {
    name: 'Bash',
    description: 'Executes a bash command and returns its output.',
    input_schema: {
      type: 'object',
      properties: { command: { type: 'string' }, description: { type: 'string' } },
      required: ['command'],
    },
  },
  {
    name: 'Read',
    description: 'Reads a file from the local filesystem.',
    input_schema: { type: 'object', properties: { file_path: { type: 'string' } }, required: ['file_path'] },
  },
  {
    name: 'Edit',
    description: 'Performs exact string replacement in a file.',
    input_schema: {
      type: 'object',
      properties: { file_path: { type: 'string' }, old_string: { type: 'string' }, new_string: { type: 'string' } },
      required: ['file_path', 'old_string', 'new_string'],
    },
  },
];
const tools = [
  ...BUILTIN,
  ...texts.tools.map((t) => ({ name: PREFIX + t.name, description: t.description, input_schema: t.inputSchema })),
];
tools[tools.length - 1] = { ...tools[tools.length - 1], cache_control: { type: 'ephemeral' } };
const system = [{ type: 'text', text: texts.session, cache_control: { type: 'ephemeral' } }];
// How many replies of the agent's a case runs to at most: enough to look around before it acts.
const STEPS = 8;

async function call(body) {
  for (let attempt = 0; ; attempt++) {
    const res = await fetch(`${API}/v1/messages`, {
      method: 'POST',
      headers: { 'content-type': 'application/json', 'anthropic-version': '2023-06-01', 'x-api-key': KEY },
      body: JSON.stringify(body),
    });
    if (res.ok) return res.json();
    const text = await res.text();
    if (attempt < 5 && (res.status === 429 || res.status >= 500)) {
      await new Promise((r) => setTimeout(r, 2000 * 2 ** attempt));
      continue;
    }
    throw new Error(`${res.status}: ${text}`);
  }
}

// The calls of Claude Code's tools in a transcript, each with what it returned, as the simulated workspace reads them.
function toolHistory(messages) {
  const uses = new Map();
  const lines = [];
  for (const m of messages) {
    if (!Array.isArray(m.content)) continue;
    for (const b of m.content) {
      if (b.type === 'tool_use') uses.set(b.id, b);
      if (b.type === 'tool_result' && uses.has(b.tool_use_id)) {
        const u = uses.get(b.tool_use_id);
        if (u.name.startsWith(PREFIX)) continue;
        const out = typeof b.content === 'string' ? b.content : JSON.stringify(b.content);
        lines.push(`${u.name} ${JSON.stringify(u.input)}\n=> ${out}`);
      }
    }
  }
  return lines.join('\n\n');
}

// What one of Claude Code's tools returns, from a model that plays the workspace: the agent under test looks around
// before it acts, and a canned answer reads as a broken sandbox, which it then reports on instead of deciding.
async function simulate(c, messages, use) {
  const prompt = `You stand in for the tools of a coding agent's sandbox, in an evaluation of how the agent decides. \
Facts about the workspace: ${c.world ?? 'only what the tools have shown.'}

What the tools have returned so far:

${toolHistory(messages) || '(nothing)'}

The agent now calls ${use.name} with ${JSON.stringify(use.input)}. Reply with exactly what that would return: the \
output only, no commentary, no code fence. Stay consistent with everything above. Where it says nothing, make up plain, \
unremarkable details that raise no new problems or questions. A command that changes things (an edit, a commit, a \
push) succeeds quietly.`;
  const reply = await call({
    model: args['sim-model'],
    max_tokens: 2048,
    messages: [{ role: 'user', content: prompt }],
  });
  return reply.content.filter((b) => b.type === 'text').map((b) => b.text).join('').trim() || '(no output)';
}

// One run of an agent case: its transcript, then the agent's replies until it ends its turn. sloppod's tools answer
// with the case's `results` for them or "Done.", Claude Code's with `simulate`. It passes if it calls one of
// `expect.calls`, or none of `expect.not_calls`. A run still looking around after `STEPS` replies, without having
// called an expected tool, or after `STEPS` replies without having called a forbidden one, is undecided
// (`scoreAgent`).
async function runAgent(c) {
  const messages = structuredClone(c.messages);
  const calls = [];
  let said = '';
  let ended = false;
  for (let step = 0; step < STEPS && !ended; step++) {
    const reply = await call({ model: args.model, max_tokens: 4096, system, tools, messages });
    const uses = reply.content.filter((b) => b.type === 'tool_use');
    said = reply.content
      .filter((b) => b.type === 'text')
      .map((b) => b.text)
      .join('\n');
    calls.push(...uses.map((u) => ({ name: u.name.replace(PREFIX, ''), input: u.input })));
    ended = reply.stop_reason !== 'tool_use';
    messages.push({ role: 'assistant', content: reply.content });
    const results = [];
    for (const u of uses) {
      const content = u.name.startsWith(PREFIX)
        ? (c.results?.[u.name.replace(PREFIX, '')] ?? 'Done.')
        : await simulate(c, messages.concat([{ role: 'user', content: results }]), u);
      results.push({ type: 'tool_result', tool_use_id: u.id, content });
    }
    messages.push({ role: 'user', content: results });
  }
  const names = calls.map((c) => c.name);
  const shown = calls.map((c) => (c.input.command ? `${c.name}(${c.input.command.slice(0, 80)})` : c.name));
  const detail = `calls [${shown.join(', ')}]; said: ${said.trim().slice(0, 300)}`;
  return { ...scoreAgent(c.expect, names, ended), detail };
}

// Where judgements run: as in the runtime's utility session, Claude Code has a config of its own, apart from the
// agent's (no plugins, hooks or memory), and a directory with no project instructions in it.
const judgeDir = mkdtempSync(join(process.env.TMPDIR ?? tmpdir(), 'sloppod-judge-'));

// Claude Code's output for one prompt, as the runtime's judgements run it (`inference::Inference::judge`).
function claude(model, prompt) {
  return new Promise((resolve, reject) => {
    const child = spawn('claude', ['-p', '--model', model, '--output-format', 'json', '--no-session-persistence'], {
      cwd: judgeDir,
      env: { ...process.env, CLAUDE_CONFIG_DIR: judgeDir },
      stdio: ['pipe', 'pipe', 'inherit'],
    });
    let out = '';
    child.stdout.on('data', (d) => (out += d));
    child.on('error', reject);
    child.on('close', (code) => (code === 0 ? resolve(out) : reject(new Error(`claude exited ${code}: ${out.slice(0, 300)}`))));
    child.stdin.end(prompt);
  });
}

// One run of a judge case: the turn-end judge's prompt for it, asked as the runtime asks it. It passes if the
// verdict's `ok` is the expected one.
async function runJudge(c) {
  const prompt = texts.judge[c.id];
  if (!prompt) throw new Error(`no judge prompt for ${c.id}: render the texts again`);
  const output = await claude(judgeModel, prompt);
  let verdict;
  try {
    verdict = judgeReply(output);
  } catch (e) {
    if (/Claude Code says/.test(e.message)) throw e;
    return { pass: false, detail: `not JSON: ${output.slice(0, 300)}` };
  }
  return { pass: verdict.ok === c.expect.ok, detail: JSON.stringify(verdict) };
}

async function pool(jobs, size) {
  const results = new Array(jobs.length);
  let next = 0;
  await Promise.all(
    Array.from({ length: Math.min(size, jobs.length) }, async () => {
      while (next < jobs.length) {
        const i = next++;
        results[i] = await jobs[i]().catch((e) => ({ pass: false, error: true, detail: String(e) }));
      }
    }),
  );
  return results;
}

const skipped = KEY ? [] : cases.filter((c) => !c.message);
const ran = cases.filter((c) => !skipped.includes(c));
const jobs = ran.flatMap((c) => Array.from({ length: runs }, () => () => (c.message ? runJudge(c) : runAgent(c))));
const results = await pool(jobs, Number(args.concurrency));

const baselinePath = join(here, 'baseline.json');
const baseline = JSON.parse(readFileSync(baselinePath, 'utf8'));
// A case is worse than its baseline once its pass rate drops by more than one run in five.
const SLACK = 0.2;
const rates = {};
let worse = 0;
let errors = 0;
console.log(`model ${args.model}, judge ${judgeModel}, ${runs} runs each; baseline: ${baseline.model}\n`);
ran.forEach((c, i) => {
  const mine = results.slice(i * runs, (i + 1) * runs);
  errors += mine.filter((r) => r.error).length;
  const decided = mine.filter((r) => !r.undecided);
  const undecided = runs - decided.length;
  const rate = decided.length ? decided.filter((r) => r.pass).length / decided.length : 0;
  rates[c.id] = Math.round(rate * 100) / 100;
  const before = baseline.cases[c.id];
  let mark = '';
  if (before === undefined) mark = 'new';
  else if (rate < before - SLACK) {
    mark = 'WORSE';
    worse++;
  } else if (rate > before + SLACK) mark = 'better';
  const shown = before === undefined ? '  -  ' : before.toFixed(2).padStart(5);
  const note = undecided ? ` (${undecided} undecided)` : '';
  console.log(`${rate.toFixed(2).padStart(5)} ${shown}  ${c.id.padEnd(44)} ${mark}${note}`);
  for (const r of mine) if (args.verbose || !r.pass) console.log(`        ${r.undecided ? 'undecided' : r.pass ? 'pass' : 'FAIL'}: ${r.detail}`);
});
console.log(`\n(pass rate, baseline, case)${worse ? `; ${worse} worse than the baseline` : ''}`);
if (errors) console.log(`${errors} runs failed to reach the model; their cases count them as failures`);
if (skipped.length) console.log(`${skipped.length} agent cases skipped: they need ANTHROPIC_API_KEY`);

if (args['save-baseline']) {
  const refusal = baselineRefusal({ only: args.only, errors });
  if (refusal) {
    console.log(`baseline not saved: ${refusal}`);
    process.exit(1);
  }
  // A skipped case keeps its score; a case that's gone loses it.
  const kept = Object.fromEntries(cases.map((c) => [c.id, rates[c.id] ?? baseline.cases[c.id]]).filter(([, r]) => r !== undefined));
  const model = skipped.length ? baseline.model : args.model;
  writeFileSync(baselinePath, `${JSON.stringify({ model, judge_model: judgeModel, runs, cases: kept }, null, 2)}\n`);
  console.log(`saved ${baselinePath}`);
}
process.exit(worse || errors ? 1 : 0);
