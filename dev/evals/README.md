# Evals of the agent's texts (#447)

These evals check that the session prompt, sloppod's tool descriptions and the turn-end judge's prompt (ADR 26) still steer a model away from mistakes the agents have made. They make model calls, so they run on demand only, never in CI: `mise run evals`, from a session that has model access (the `model` grant), or anywhere with `ANTHROPIC_API_KEY` set.

```sh
mise run evals                        # every case, 5 runs each, on claude-haiku-5-5
mise run evals -- --only highlight/   # the cases whose id contains this
mise run evals -- --runs 10 --verbose # more runs, with every run's calls and reply
mise run evals -- --model claude-sonnet-5-5
mise run evals -- --save-baseline     # store these pass rates as the baseline
```

`dev/evals/evals.sh` first renders the live texts from the runtime's code (`writes_the_texts_for_the_evals` in `crates/runtime/src/evals.rs`, an ignored test, so it reaches the crate's private parts) into `target/eval-texts.json`, then `run.mjs` runs each case on them. The texts are what a fully granted work session gets, not on autopilot. The judge's prompt is rendered for each judge case from its message and what's in flight.

## Cases

Each file in `cases/` holds a list of cases, each with an `id`, what it's `about` (the issue or pull request whose mistake it reproduces) and what it `expect`s. There are two kinds:

- **Agent cases** have `messages`: a session's transcript up to the point where the agent decides, in the Messages API's form. The model gets the session prompt as its system prompt and sloppod's tools as `mcp__sloppod__<name>`, next to stand-ins for Claude Code's `Bash`, `Read` and `Edit`. It replies for up to 8 steps. A call of sloppod's tools returns the case's `results` for that tool, or `Done.`. A call of Claude Code's is answered by another model (`--sim-model`, Haiku by default) that plays the workspace from what the tools have returned so far and the case's `world`, if it has one: agents look around before they act, and a canned answer reads as a broken sandbox, which they then report on instead of deciding. A run passes if it calls a tool in `expect.calls`, or none of the tools in `expect.not_calls`. A run that's still looking around after 8 steps without having called an expected tool is undecided and counts neither way.
- **Judge cases** have the agent's last `message`, a sub-session's `task` if it is one, and what's `in_flight` for the session (sub-sessions that aren't working as `[title, doing]`, proposals waiting for the user, open questions; a sub-session at work or a proposal in review skips the check, so no case has one). They run on the judge's own model and pass if the verdict's `ok` is `expect.ok`.

A new case reproduces a mistake an agent really made, and fails on the texts from before its fix. Pair it with a control case: one where the opposite behaviour is right, so a fix that overcorrects shows up too. To show that a case fails before its fix, render the texts, revert the fix's wording in `target/eval-texts.json` by hand (or render them on a checkout from before the fix), and run `node dev/evals/run.mjs --texts <that file> --only <case>`.

## Reading the report

Each line is a case's pass rate, its baseline in `baseline.json`, and the case. A case more than 0.2 below its baseline is marked `WORSE`, and the run exits 1. A few runs on a small model are noisy: run it again, or with `--runs 10`, before trusting a drop. A pull request that changes the session prompt, a tool's description or the judge's prompt puts its report in its description. If the change improves a case, or adds cases, it updates the baseline with `--save-baseline` in the same pull request.

The texts are only part of what a session's agent sees: Claude Code adds its own system prompt and tools, which the evals stand in for with one line and three short tools. What a case shows is how the texts steer a model, not how a session behaves end to end.

A case's transcript is short, and some mistakes only show in long sessions. The highlight that only said a proposal waited for review (#545) came after hours of work and many "the user hasn't heard from you in a while" reminders; `highlight/review-passed` doesn't reproduce it on the texts from before the fix, on Haiku, Sonnet or Opus. It stays as a guard against that mistake coming back, not as proof of the fix.
