// How a run of a case scores (#447), apart from running it, so it can be tested without a model.

// Whether a call is one a case names: by its tool's name, or, given as `{"name", "input"}`, by its name and a regular
// expression its input (as JSON) has to match, for a case where only some uses of a tool count.
function named(want, call) {
  if (typeof want === 'string') return call.name === want;
  return call.name === want.name && new RegExp(want.input).test(JSON.stringify(call.input ?? {}));
}

// An agent case's run, from the calls it made (`{name, input}`, or just names), whether it ended its turn and what
// it wrote after its last call: it passes if it made one of `expect.calls`, or ended its turn having made none of
// `expect.not_calls` (given both, the first of either it made decides). With `expect.says`, a regular expression, it
// passes only if it ended its turn with words that match it after its last call, and, with `expect.calls` too, made
// one of those as well: the answer has to come after the closing calls. A forbidden call fails it at once, and an expected one passes it at once; a run that stopped at
// the step limit otherwise hasn't decided, and is undecided: it counts neither way. Only `text` blocks count as
// written: on Claude Opus 5.5 what a model writes before a tool call comes back as a thinking block instead, which
// the user sees only as a summary, if at all. A call of `expect.never_calls` fails a run wherever it comes, even after an
// expected call: a question asked and then not waited for, or one asked after the work it should have come before.
export function scoreAgent(expect, made, ended, final = '') {
  const calls = made.map((c) => (typeof c === 'string' ? { name: c } : c));
  if (calls.some((c) => (expect.never_calls ?? []).some((w) => named(w, c)))) return { pass: false };
  // Whether the calls pass: given both, whichever of an expected and a forbidden call comes first decides, so a fix
  // built before the expected answer still fails it. `undefined` while neither has come.
  const decided = () => {
    for (const c of calls) {
      if ((expect.not_calls ?? []).some((w) => named(w, c))) return false;
      if ((expect.calls ?? []).some((w) => named(w, c))) return true;
    }
    return expect.calls ? undefined : true;
  };
  if (expect.says) {
    // A forbidden call fails a run even at the step limit; given `calls` too, only if it came first.
    if (!ended) return decided() === false ? { pass: false } : { undecided: true };
    return { pass: new RegExp(expect.says, 'i').test(final) && decided() === true };
  }
  const pass = decided();
  if (pass === false || (pass === true && expect.calls)) return { pass };
  return ended ? { pass: pass === true } : { undecided: true };
}

// The JSON a judgement answered with, from Claude Code's JSON output, as the runtime reads it (`inference::reply`):
// the model's reply is in `result`, and may come fenced as a code block.
export function judgeReply(output) {
  const out = JSON.parse(output);
  if (out.is_error === true) throw new Error(`Claude Code says: ${out.result}`);
  if (typeof out.result !== 'string') throw new Error("no result in Claude Code's output");
  let text = out.result.trim();
  const fenced = text.match(/^```(?:json)?([\s\S]*)```$/);
  if (fenced) text = fenced[1];
  return JSON.parse(text.trim());
}

// What a run of rates writes as the baseline, or why it doesn't: a run that failed to reach the model says nothing
// about the texts, and would replace a case's score with an outage.
export function baselineRefusal({ only, errors }) {
  if (only) return "it needs every case: don't pass --only";
  if (errors) return `${errors} runs failed to reach the model`;
  return null;
}

// A review case's run, from the arguments its reviewer would give `submit_review`: with `expect.raises`, it passes if
// a finding whose title or explanation matches `matching` (a regular expression) has one of the severities `at`; with
// `expect.not_raises`, if none does. Findings it reports again from the last round count as well as new ones. With
// `expect.verdict`, the verdict has to be that one too. A run that leaves one of `prior` (the last round's ids)
// neither reported again nor resolved fails, as the runtime refuses that submission.
export function scoreReview(expect, review, prior = []) {
  const findings = Array.isArray(review?.findings) ? review.findings : [];
  const resolved = Array.isArray(review?.resolved) ? review.resolved : [];
  if (prior.some((id) => !resolved.includes(id) && !findings.some((f) => f.prior === id))) return { pass: false };
  if (expect.verdict && review?.verdict !== expect.verdict) return { pass: false };
  const hits = (want) => {
    const matching = new RegExp(want.matching, 'i');
    return findings.some((f) => want.at.includes(f.severity) && matching.test(`${f.title ?? ''}\n${f.explanation ?? ''}`));
  };
  if (expect.raises && !hits(expect.raises)) return { pass: false };
  if (expect.not_raises && hits(expect.not_raises)) return { pass: false };
  return { pass: true };
}

// What a review case's reviewer would submit, from Claude Code's JSON output: the outermost JSON object in its reply,
// which may come with a line of prose or a fence around it, as the tool call it stands in for would carry no such text.
export function reviewReply(output) {
  const out = JSON.parse(output);
  if (out.is_error === true) throw new Error(`Claude Code says: ${out.result}`);
  if (typeof out.result !== 'string') throw new Error("no result in Claude Code's output");
  const text = out.result;
  return JSON.parse(text.slice(text.indexOf('{'), text.lastIndexOf('}') + 1));
}
