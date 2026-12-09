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
// the user sees only as a summary, if at all.
export function scoreAgent(expect, made, ended, final = '') {
  const calls = made.map((c) => (typeof c === 'string' ? { name: c } : c));
  const any = (wants) => calls.some((c) => wants.some((w) => named(w, c)));
  if (expect.says) {
    if (!ended) return { undecided: true };
    return { pass: new RegExp(expect.says, 'i').test(final) && (!expect.calls || any(expect.calls)) };
  }
  if (expect.calls) {
    // Given both, whichever comes first decides: a fix built before the expected answer still fails it.
    for (const c of calls) {
      if ((expect.not_calls ?? []).some((w) => named(w, c))) return { pass: false };
      if (expect.calls.some((w) => named(w, c))) return { pass: true };
    }
    return ended ? { pass: false } : { undecided: true };
  }
  if (any(expect.not_calls)) return { pass: false };
  return ended ? { pass: true } : { undecided: true };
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
