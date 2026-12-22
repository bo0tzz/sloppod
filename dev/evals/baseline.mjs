// Which cases a run of the evals runs, and what it saves of them (#447), apart from running them, so it can be tested
// without a model. Each case's baseline entry keeps a hash of everything the case's runs depend on that the evals can
// see, so a run on unchanged inputs runs nothing, and saving keeps the entries of the cases it didn't run.

import { createHash } from 'node:crypto';
import { readFileSync } from 'node:fs';
import { dirname, join } from 'node:path';
import { fileURLToPath } from 'node:url';

const here = dirname(fileURLToPath(import.meta.url));

// The eval code that decides how a case runs and scores: a change to it runs every case again.
export const CODE = ['agent.mjs', 'baseline.mjs', 'run.mjs', 'score.mjs', 'simulate.mjs', 'sloppod-mcp.mjs'];

export function codeHash(files = CODE) {
  const hash = createHash('sha256');
  for (const f of files) hash.update(`${f}\0${readFileSync(join(here, f), 'utf8')}\0`);
  return hash.digest('hex');
}

// What a case is given from the rendered texts: a judge case its own judge prompt; a review case its own round prompt
// and the reviewer's instructions; an agent case the whole session prompt (the variant without a repository if it has
// none), every tool's text and the notice it ends with, if any. Every agent case gets the whole prompt and every tool,
// so a change to any of them runs them all: picking cases by the tool they're about would hide knock-on regressions.
function caseTexts(c, texts) {
  if (c.message) return { judge: texts.judge?.[c.id] ?? null };
  if (c.review) return { review: texts.review?.[c.id] ?? null, instructions: texts.review_instructions ?? null };
  return {
    session: (c.repository === false ? texts.session_without_repository : texts.session) ?? null,
    tools: texts.tools ?? null,
    notice: texts.notices?.[c.id] ?? null,
  };
}

// The models a case runs on: a judge case the judge's; a review case its own or `--model`; an agent case its own or
// `--model`, and `--sim-model` for its simulated tools.
function caseModels(c, { model, simModel, judgeModel }) {
  if (c.message) return [judgeModel];
  if (c.review) return [c.model ?? model];
  return [c.model ?? model, simModel];
}

// The hash of a case's inputs: its texts, the case itself, the models it runs on and the eval code (`code`, from
// `codeHash`). What it can't see, such as a new release of Claude Code or
// a model behind the same name, takes `--all`.
export function caseHash(c, texts, { model, simModel, judgeModel, code }) {
  const inputs = { case: c, texts: caseTexts(c, texts), models: caseModels(c, { model, simModel, judgeModel }), code };
  return createHash('sha256').update(JSON.stringify(inputs)).digest('hex').slice(0, 16);
}

// The cases a run runs: with `all`, or `runs` given (asking for more samples, or fewer, of the same inputs), every
// case; otherwise those with no baseline entry or whose hash differs from the stored one. `only` filters either.
// `skipped` counts the cases left out as unchanged.
export function selectCases(cases, entries, hashes, { all = false, only, runs } = {}) {
  const wanted = cases.filter((c) => !only || c.id.includes(only));
  const run = wanted.filter((c) => all || runs !== undefined || entries[c.id]?.hash !== hashes[c.id]);
  return { run, skipped: wanted.length - run.length };
}

// The baseline's entries after a run: each case that ran gets its rate, runs and hash, and every other case keeps its
// entry as it was. Entries of cases no longer in `cases/` go.
export function mergeBaseline(entries, ran, ids) {
  const merged = { ...entries, ...ran };
  return Object.fromEntries(ids.filter((id) => merged[id] !== undefined).map((id) => [id, merged[id]]));
}

// What a run saves as the baseline, or why it doesn't: a run that failed to reach the model says nothing about the
// texts, and would replace a case's score with an outage.
export function baselineRefusal({ errors }) {
  if (errors) return `${errors} runs failed to reach the model`;
  return null;
}
