// How a run of a case scores (#447), apart from running it, so it can be tested without a model.

// An agent case's run, from the tools it called and whether it ended its turn: it passes if it called one of
// `expect.calls`, or ended its turn having called none of `expect.not_calls`. A forbidden call fails it at once, and
// an expected one passes it at once; a run that stopped at the step limit otherwise hasn't decided, and is undecided:
// it counts neither way.
export function scoreAgent(expect, names, ended) {
  if (expect.calls) {
    if (names.some((n) => expect.calls.includes(n))) return { pass: true };
    return ended ? { pass: false } : { undecided: true };
  }
  if (names.some((n) => expect.not_calls.includes(n))) return { pass: false };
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
