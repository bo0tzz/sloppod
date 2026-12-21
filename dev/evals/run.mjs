#!/usr/bin/env node
// Runs the evals (#447): each case several times on a cheap model, against the live texts that
// `writes_the_texts_for_the_evals` (crates/runtime/src/evals.rs) renders, and reports each case's pass rate against
// the stored baseline. By default it runs only the cases whose inputs changed since the baseline (`baseline.mjs`), and
// prints each case's line as its runs finish. `mise run evals` renders the texts and runs this; see README.md.
//
// Every kind of case runs through Claude Code, on the account it's logged in with: judge cases as the runtime's
// judgements do (ADR 26), a one-shot `claude -p`; review cases as a one-shot `claude -p` with the reviewer's
// instructions; agent cases as a session's agent runs (`agent.mjs`).

import { spawn } from 'node:child_process';
import { mkdtempSync, readFileSync, readdirSync, renameSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { dirname, join } from 'node:path';
import { fileURLToPath } from 'node:url';
import { parseArgs } from 'node:util';

import { runAgent } from './agent.mjs';
import { baselineRefusal, caseHash, codeHash, mergeBaseline, selectCases } from './baseline.mjs';
import { judgeReply, reviewReply, scoreAgent, scoreReview } from './score.mjs';

const here = dirname(fileURLToPath(import.meta.url));
const { values: args } = parseArgs({
  options: {
    texts: { type: 'string', default: process.env.SLOPPOD_EVAL_TEXTS },
    model: { type: 'string', default: 'claude-haiku-5-5' },
    'judge-model': { type: 'string' },
    'sim-model': { type: 'string', default: 'claude-haiku-5-5' },
    runs: { type: 'string' },
    only: { type: 'string' },
    all: { type: 'boolean', default: false },
    'save-hashes': { type: 'boolean', default: false },
    concurrency: { type: 'string', default: '4' },
    'save-baseline': { type: 'boolean', default: false },
    verbose: { type: 'boolean', short: 'v', default: false },
  },
});
if (!args.texts) throw new Error('--texts or SLOPPOD_EVAL_TEXTS names the rendered texts');
// A copy of the texts for this run alone, which the agents' stand-in MCP servers read: the hashes and every run of a case
// see the same texts even if the file is rendered again or edited meanwhile.
const textsRaw = readFileSync(args.texts, 'utf8');
const texts = JSON.parse(textsRaw);
const textsPath = join(mkdtempSync(join(process.env.TMPDIR ?? tmpdir(), 'sloppod-texts-')), 'texts.json');
writeFileSync(textsPath, textsRaw);
const runs = Number(args.runs ?? 5);
const judgeModel = args['judge-model'] ?? texts.judge_model;

const cases = readdirSync(join(here, 'cases'))
  .filter((f) => f.endsWith('.json'))
  .sort()
  .flatMap((f) => JSON.parse(readFileSync(join(here, 'cases', f), 'utf8')));

const baselinePath = join(here, 'baseline.json');
const baseline = JSON.parse(readFileSync(baselinePath, 'utf8'));
const code = codeHash();
const hashes = Object.fromEntries(
  cases.map((c) => [c.id, caseHash(c, texts, { model: args.model, simModel: args['sim-model'], judgeModel, code })]),
);
const ids = cases.map((c) => c.id);
// Merges into the baseline as it is when saving, not as it was when the run began, so another run's save meanwhile stays
// (two saves at the same instant can still race), and replaces it whole, so no one reads it half written.
// Leaves the file as it is when that changes nothing.
function saveBaseline(entries) {
  const now = readFileSync(baselinePath, 'utf8');
  const next = `${JSON.stringify({ cases: mergeBaseline(JSON.parse(now).cases, entries, ids) }, null, 2)}\n`;
  if (next === now) return;
  writeFileSync(`${baselinePath}.tmp`, next);
  renameSync(`${baselinePath}.tmp`, baselinePath);
}

// Stores each case's hash as it is now, keeping its rate, without running anything: for a change known to leave the
// results as they were, such as one to the eval code's comments. Cases with no baseline entry stay without one.
if (args['save-hashes']) {
  const kept = Object.fromEntries(
    cases.filter((c) => !args.only || c.id.includes(args.only)).filter((c) => baseline.cases[c.id]).map((c) => [c.id, { ...baseline.cases[c.id], hash: hashes[c.id] }]),
  );
  saveBaseline(kept);
  console.log(`saved the hashes of ${Object.keys(kept).length} cases in ${baselinePath}`);
  process.exit(0);
}

const { run: ran, skipped } = selectCases(cases, baseline.cases, hashes, { all: args.all, only: args.only, runs: args.runs });
const unchanged = skipped ? `${skipped} cases skipped as unchanged since the baseline (--all runs them)` : '';
if (!ran.length) {
  // Still takes out the entries of cases that are gone.
  if (args['save-baseline']) saveBaseline({});
  console.log(`nothing to run: ${unchanged || 'no case matches'}`);
  process.exit(0);
}

// One run of an agent case, scored: it passes if it calls one of `expect.calls`, or none of `expect.not_calls`, or
// ends its turn writing `expect.says` after its last call. A run still looking around at the step limit is undecided (`scoreAgent`).
async function agentCase(c) {
  const run = await runAgent(c, { texts, textsPath, model: args.model, simModel: args['sim-model'] });
  const shown = run.calls.map((c) => (c.input?.command ? `${c.name}(${c.input.command.slice(0, 80)})` : c.name));
  const said = run.final.trim().slice(0, 300);
  return { ...scoreAgent(c.expect, run.calls, run.ended, run.final), detail: `calls [${shown.join(', ')}]; said: ${said}` };
}

// Where judgements run: as in the runtime's utility session, Claude Code has a config of its own, apart from the
// agent's (no plugins, hooks or memory), and a directory with no project instructions in it.
const judgeDir = mkdtempSync(join(process.env.TMPDIR ?? tmpdir(), 'sloppod-judge-'));

// Claude Code's output for one prompt, as the runtime's judgements run it (`inference::Inference::judge`), or with
// more arguments (a review case's system prompt and no tools).
function claude(model, prompt, more = []) {
  return new Promise((resolve, reject) => {
    const child = spawn('claude', ['-p', '--model', model, '--output-format', 'json', '--no-session-persistence', ...more], {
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

// What a review case's reviewer is given besides the round's prompt: in place of its checkout and the
// `submit_review` tool, the code it would read, and an answer in that tool's form.
const REVIEW_RUN = `

(In this run you have no checkout, commands or tools: the diff and the code you'd read are below, and they're all there
is. Instead of calling \`submit_review\`, answer with the JSON object you'd give it, and nothing else:
{"verdict": "pass" | "changes", "summary": "...", "findings": [{"severity": "p0" | "p1" | "p2", "category": "...",
"title": "...", "explanation": "...", "path": "...", "line": 1, "suggested_fix": "...", "prior": "id it reports again"}],
"resolved": ["ids"]})

`;

// One run of a review case (ADR 24): the reviewer's standing instructions as its system prompt, and the round's prompt
// with the case's code. In the runtime the reviewer is Codex with a checkout; here it's Claude Code on --model, reading
// only what the case gives it. It passes as `scoreReview` scores what it would submit.
async function runReview(c) {
  const prompt = texts.review?.[c.id];
  if (!prompt) throw new Error(`no review prompt for ${c.id}: render the texts again`);
  const output = await claude(c.model ?? args.model, prompt + REVIEW_RUN + c.review.code, ['--system-prompt', texts.review_instructions, '--tools', '']);
  let review;
  try {
    review = reviewReply(output);
  } catch (e) {
    if (/Claude Code says/.test(e.message)) throw e;
    return { pass: false, detail: `not JSON: ${output.slice(0, 300)}` };
  }
  const shown = (review.findings ?? []).map((f) => `[${f.prior ?? 'new'}] ${f.severity} ${f.title}`);
  const prior = (c.review.previous?.findings ?? []).map((f) => f.id);
  return { ...scoreReview(c.expect, review, prior), detail: `${review.verdict}; resolved [${review.resolved ?? []}]; ${shown.join('; ')}` };
}

// Runs the jobs, `size` at a time, calling `done` with each job's index and result as it finishes.
async function pool(jobs, size, done) {
  let next = 0;
  await Promise.all(
    Array.from({ length: Math.min(size, jobs.length) }, async () => {
      while (next < jobs.length) {
        const i = next++;
        done(i, await jobs[i]().catch((e) => ({ pass: false, error: true, detail: String(e) })));
      }
    }),
  );
}

// A case is worse than its baseline once its pass rate drops by more than one run in five.
const SLACK = 0.2;
const entries = {};
const lines = {};
let worse = 0;
let errors = 0;

// A case's report line, printed as soon as its last run finishes, with the runs that failed (or all, with --verbose).
function report(c, mine) {
  errors += mine.filter((r) => r.error).length;
  const decided = mine.filter((r) => !r.undecided);
  const undecided = runs - decided.length;
  const rate = decided.length ? decided.filter((r) => r.pass).length / decided.length : 0;
  entries[c.id] = { rate: Math.round(rate * 100) / 100, runs, hash: hashes[c.id] };
  const before = baseline.cases[c.id]?.rate;
  let mark = '';
  if (before === undefined) mark = 'new';
  else if (rate < before - SLACK) {
    mark = 'WORSE';
    worse++;
  } else if (rate > before + SLACK) mark = 'better';
  const shown = before === undefined ? '  -  ' : before.toFixed(2).padStart(5);
  const note = undecided ? ` (${undecided} undecided)` : '';
  lines[c.id] = `${rate.toFixed(2).padStart(5)} ${shown}  ${c.id.padEnd(44)} ${mark}${note}`;
  console.log(lines[c.id]);
  for (const r of mine) if (args.verbose || !r.pass) console.log(`        ${r.undecided ? 'undecided' : r.pass ? 'pass' : 'FAIL'}: ${r.detail}`);
}

console.log(`model ${args.model}, judge ${judgeModel}, ${runs} runs each of ${ran.length} cases${unchanged ? `; ${unchanged}` : ''}\n`);
const jobs = ran.flatMap((c) => Array.from({ length: runs }, () => () => (c.message ? runJudge(c) : c.review ? runReview(c) : agentCase(c))));
const results = new Array(jobs.length);
const left = ran.map(() => runs);
await pool(jobs, Number(args.concurrency), (i, result) => {
  results[i] = result;
  const k = Math.floor(i / runs);
  if (--left[k] === 0) report(ran[k], results.slice(k * runs, (k + 1) * runs));
});

// The cases finish out of order: the summary lists them again in order.
if (ran.length > 1) console.log(`\n${ran.map((c) => lines[c.id]).join('\n')}`);
console.log(`\n(pass rate, baseline, case)${worse ? `; ${worse} worse than the baseline` : ''}`);
if (unchanged) console.log(unchanged);
if (errors) console.log(`${errors} runs failed to reach the model; their cases count them as failures`);

if (args['save-baseline']) {
  const refusal = baselineRefusal({ errors });
  if (refusal) {
    console.log(`baseline not saved: ${refusal}`);
    process.exit(1);
  }
  saveBaseline(entries);
  console.log(`saved ${ran.length} cases in ${baselinePath}`);
}
process.exit(worse || errors ? 1 : 0);
