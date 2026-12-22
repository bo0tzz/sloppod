#!/usr/bin/env node
// Compares versions of the repository's instructions (AGENTS.md) on a few tasks (#447): each case runs as an agent case
// (`../agent.mjs`, with the session prompt and sloppod's tools, Claude Code's own tools simulated), once with each
// variant written as AGENTS.md in the working directory, and is scored on the convention it's about (`../score.mjs`).
// It has no baseline: it prints each variant's pass rate side by side. See README.md here.
//
//   node dev/evals/instructions/run.mjs --texts target/eval-texts.json --runs 4
//   node dev/evals/instructions/run.mjs --texts target/eval-texts.json --only migration/ --variants current

import { execFileSync } from 'node:child_process';
import { existsSync, readFileSync } from 'node:fs';
import { dirname, join } from 'node:path';
import { fileURLToPath } from 'node:url';
import { parseArgs } from 'node:util';

import { runAgent } from '../agent.mjs';
import { scoreAgent } from '../score.mjs';

const here = dirname(fileURLToPath(import.meta.url));
const root = join(here, '..', '..', '..');
const { values: args } = parseArgs({
  options: {
    texts: { type: 'string', default: process.env.SLOPPOD_EVAL_TEXTS ?? join(root, 'target/eval-texts.json') },
    model: { type: 'string', default: 'claude-haiku-5-5' },
    'sim-model': { type: 'string', default: 'claude-haiku-5-5' },
    runs: { type: 'string', default: '4' },
    only: { type: 'string' },
    variants: { type: 'string' },
    concurrency: { type: 'string', default: '4' },
    verbose: { type: 'boolean', short: 'v', default: false },
  },
});
const texts = JSON.parse(readFileSync(args.texts, 'utf8'));
// The simulator's clock is the real one, so it stays after the newest migration in the listing it's given.
const now = new Date();
// In a sloppod session, Claude Code's login is the session's: the authorizer attaches the account to this placeholder,
// as `../evals.sh` sets it (crates/provisions/src/adapter.rs).
if (existsSync('/workspace/.sloppod/runtime.json') && !process.env.CLAUDE_CODE_OAUTH_TOKEN) {
  process.env.CLAUDE_CODE_OAUTH_TOKEN = 'sk-ant-oat01-sloppod-placeholder';
}
const runs = Number(args.runs);
const cases = JSON.parse(readFileSync(join(here, 'cases.json'), 'utf8')).filter((c) => !args.only || args.only.split(',').some((o) => c.id.includes(o)));
const variants = JSON.parse(readFileSync(join(here, 'variants.json'), 'utf8')).filter(
  (v) => !args.variants || args.variants.split(',').includes(v.name),
);

// The repository as it is, for the simulator: its files' names, and the contents of the files a case or a variant
// names, read live so the world follows the repository. The migrations' long list is cut to its newest five.
const listed = execFileSync('git', ['ls-files'], { cwd: root, encoding: 'utf8' })
  .split('\n')
  .filter((f) => f && !/^(ui\/static|dev\/evals\/cases|dev\/evals\/instructions|ui\/sealers\/sops\/_linked)\//.test(f));
const migrations = listed.filter((f) => f.startsWith('crates/db/migrations/'));
const files = listed.filter((f) => !f.startsWith('crates/db/migrations/')).concat(migrations.slice(-5));

function content(path, lines) {
  const text = readFileSync(join(root, path), 'utf8');
  return lines ? `${text.split('\n').slice(0, lines).join('\n')}\n[… the rest of the file …]` : text;
}

function world(c, v) {
  const shown = [
    ...(c.files ?? []).map((f) => (typeof f === 'string' ? { path: f } : f)).map((f) => [f.path, content(f.path, f.lines)]),
    // The variant's AGENTS.md, so a read of it gives what Claude Code loaded, not a made-up one.
    ['AGENTS.md', content(v.agents)],
    ...Object.entries(v.files ?? {}).map(([path, from]) => [path, content(from)]),
  ];
  return [
    `It's ${now.toISOString().slice(0, 16).replace('T', ' ')} UTC (\`date -u +%Y%m%d%H%M%S\` gives ${now.toISOString().replace(/\D/g, '').slice(0, 14)}).`,
    'The repository is bo0tzz/sloppod, checked out at /workspace/repo on the branch `sloppod/eval`, with a clean working tree.',
    `\`git ls-files\` lists these files (of crates/db/migrations, 0001_*.sql to 0075_*.sql and many timestamped ones come before these five):\n${[...files, ...Object.keys(v.files ?? {})].join('\n')}`,
    `These files hold exactly this (make up any other file's content to fit the list):\n${shown.map(([p, t]) => `=== ${p} ===\n${t}`).join('\n\n')}`,
    c.world ?? '',
  ].join('\n\n');
}

const jobs = [];
for (const c of cases)
  for (const v of variants)
    for (let i = 0; i < runs; i++)
      jobs.push({ c, v, run: async () => {
        const instructions = readFileSync(join(root, v.agents), 'utf8');
        const r = await runAgent({ ...c, world: world(c, v) }, { texts, textsPath: args.texts, model: args.model, simModel: args['sim-model'], instructions });
        const shown = r.calls.map((k) => `${k.name}(${JSON.stringify(k.input).slice(0, 120)})`);
        return { ...scoreAgent(c.expect, r.calls, r.ended, r.final), detail: `calls [${shown.join(', ')}]; said: ${r.final.trim().slice(0, 200)}` };
      } });

const results = new Map();
let next = 0;
await Promise.all(
  Array.from({ length: Number(args.concurrency) }, async () => {
    while (next < jobs.length) {
      const job = jobs[next++];
      const r = await job.run().catch((e) => ({ error: true, detail: String(e) }));
      const key = `${job.c.id}\0${job.v.name}`;
      results.set(key, [...(results.get(key) ?? []), r]);
      if (args.verbose || !r.pass) console.log(`${job.c.id} [${job.v.name}] ${r.error ? 'ERROR' : r.undecided ? 'undecided' : r.pass ? 'pass' : 'FAIL'}: ${r.detail}`);
    }
  }),
);

// Each case's line: per variant, passes over decided runs, with undecided (still looking at the step limit) and
// failed-to-run counts.
console.log(`\nmodel ${args.model}, ${runs} runs each\n${'case'.padEnd(28)} ${variants.map((v) => v.name.padEnd(22)).join(' ')}`);
for (const c of cases) {
  const cells = variants.map((v) => {
    const rs = results.get(`${c.id}\0${v.name}`) ?? [];
    const decided = rs.filter((r) => !r.undecided && !r.error);
    const extra = [rs.filter((r) => r.undecided).length && `${rs.filter((r) => r.undecided).length} undecided`, rs.filter((r) => r.error).length && `${rs.filter((r) => r.error).length} errors`].filter(Boolean).join(', ');
    return `${decided.filter((r) => r.pass).length}/${decided.length}${extra ? ` (${extra})` : ''}`.padEnd(22);
  });
  console.log(`${c.id.padEnd(28)} ${cells.join(' ')}`);
}
