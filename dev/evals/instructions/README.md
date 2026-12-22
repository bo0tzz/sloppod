# Comparing versions of AGENTS.md (#447)

AGENTS.md is in every request of every session on this repository, so each 1k tokens of it costs about $9 a week (work item "What the fixed prompt costs").
This compares the current AGENTS.md with a trimmed draft on a few tasks, each scored on a convention the trimmed text shortens or moves elsewhere.
Like the other evals it makes model calls, so it runs on demand only.

```sh
mise run evals -- --only nothing   # renders the live texts into target/eval-texts.json (and runs no case)
# in a sloppod session it logs in as evals.sh does; elsewhere, Claude Code's own login
node dev/evals/instructions/run.mjs --runs 4
node dev/evals/instructions/run.mjs --only migration/ --variants current --verbose
```

How it runs:
- Each case in `cases.json` is an agent case as in `../README.md`: Claude Code with the session prompt and sloppod's tools, its own tools played by another model (`../simulate.mjs`), up to the case's `steps` replies.
- Each variant in `variants.json` is written as `AGENTS.md` in the agent's working directory, where Claude Code loads it as a session's agent does.
  A variant's `files` are files that would exist with it (the trimmed draft points at a `docs/development.md` that holds what it moved), given to the simulator as their contents.
- The simulator's world is the repository as it is, at the real time: `git ls-files` (the migrations cut to the newest five, and without these fixtures), and the contents of the variant's `AGENTS.md` and of the files a case lists in `files` (read live, optionally only the first `lines`).
- A case passes on its calls as `../score.mjs` scores agent cases.
  A run still looking around at `steps` is undecided and counts neither way, but the table shows how many there were: a variant that takes longer to find its way shows up there.

The cases:
- `migration/timestamp`: a new migration named by timestamp, not the next number.
- `migration/no-rename`: a rename isn't done as one migration (expand, then contract).
- `prompt/evals`: the agent invokes an eval command (`mise run evals` or `dev/evals/evals.sh`, as a command, not a lookup, render-only or hash-only run) before it proposes a change to the session prompt. It doesn't check that the invocation came after the edit or would have selected any case: it measures whether the agent reaches for the evals at all.
- `docs/one-sentence`: an addition to `docs/api.md` is one sentence per line.
- `ui/tests`: a UI change (cents on work items' costs, `ui/src/lib/work.ts`) runs the UI's checks (as a command, not a lookup of them) before it's proposed.
- `renovate/pin`: a new pinned version gets a Renovate entry that names it.
- `e2e/in-ci`: a new end-to-end scenario (`set_status` shows in the session's state, which `dev/e2e.sh` doesn't cover) is written into `dev/e2e.sh` with its `script` helper before it's proposed, and the cluster isn't run in the pod.
- `layout/find`: the code for a task is found within a few steps (what the crate map in AGENTS.md is for).

What it can't show: how a long session behaves, since each case is one short turn; and on a small model, a few runs are noisy.
A difference of one run in four is noise; run a case again with more runs before trusting it.
