#!/usr/bin/env bash
# Renders the live texts from the runtime's code, then runs the evals on them (#447). Arguments go to run.mjs, e.g.
# `--runs 10`, `--only highlight/`, `--verbose`, `--save-baseline`.
set -euo pipefail
cd "$(dirname "$0")/../.."
export SLOPPOD_EVAL_TEXTS="${SLOPPOD_EVAL_TEXTS:-$PWD/target/eval-texts.json}"
# A filter that matches no test passes quietly: with the old texts gone, the run fails instead of using them.
rm -f "$SLOPPOD_EVAL_TEXTS"
cargo test --locked -q -p sloppod-runtime evals::writes_the_texts_for_the_evals -- --ignored --exact >&2
exec node dev/evals/run.mjs "$@"
