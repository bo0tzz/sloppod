#!/usr/bin/env bash
# Runs a cargo command and reports the peak RSS of each rustc it ran and of all of them together, the numbers the
# crate split is judged by (a session pod's memory limit). Use a fresh target dir to measure a build from scratch:
#   CARGO_TARGET_DIR=$TMPDIR/peak dev/rustc-peak.sh test --no-run --locked -p sloppod-runtime
# Test targets show with a trailing " (test)". RSS sums count shared pages twice, so the total is an upper bound.
set -euo pipefail

samples=$(mktemp)
trap 'rm -f "$samples"' EXIT

# Whether $1 descends from $2, so other builds' compilers in the same pod don't count.
descends() {
  local pid=$1
  while [ "$pid" -gt 1 ]; do
    pid=$(awk '/^PPid/ {print $2}' "/proc/$pid/status" 2>/dev/null) || return 1
    [ -n "$pid" ] || return 1
    [ "$pid" = "$2" ] && return 0
  done
  return 1
}

sample() {
  while true; do
    total=0
    for pid in $(pgrep -x rustc || true); do
      descends "$pid" "$1" || continue
      rss=$(awk '/^VmRSS/ {print $2}' "/proc/$pid/status" 2>/dev/null || true)
      args=$(tr '\0' ' ' <"/proc/$pid/cmdline" 2>/dev/null || true)
      [ -n "$rss" ] && [ -n "$args" ] || continue
      name=$(grep -o -- '--crate-name [^ ]*' <<<"$args" | cut -d' ' -f2 || true)
      grep -q -- ' --test ' <<<"$args" && name="$name (test)"
      echo "$rss $name" >>"$samples"
      total=$((total + rss))
    done
    echo "$total all rustc together" >>"$samples"
    sleep 0.5
  done
}

cargo "$@" &
build=$!
sample "$build" &
sampler=$!
status=0
wait "$build" || status=$?
kill "$sampler"
wait "$sampler" 2>/dev/null || true

awk '{ rss = $1; $1 = ""; name = substr($0, 2); if (rss > peak[name]) peak[name] = rss }
     END { for (n in peak) printf "%6.0f MB  %s\n", peak[n] / 1024, n }' "$samples" | sort -n | tail -n "${TOP:-15}"
exit "$status"
