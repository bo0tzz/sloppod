#!/usr/bin/env bash
# End-to-end tests on the kind cluster from up.sh + deploy.sh, against a scripted model (#477): no Claude account,
# GitHub App or model calls needed. It runs dev/mock-model.js in the cluster as an endpoint, starts a real session on
# it, and has the session go through what the mock scripts: answering, egress with and without a grant, a proposal
# decided, a sub-session's report, an uploaded file, parking and waking, and a runtime restart in the middle of a
# turn. CI runs it on pull requests. It adds an endpoint credential `e2e-mock` for the user if they have none, and
# deletes the session and work graph it made.
set -euo pipefail

name=${SLOPPOD_KIND_NAME:-sloppod}
ctx=kind-$name
here=$(cd "$(dirname "$0")" && pwd)
root=$(dirname "$here")
port=${SLOPPOD_E2E_PORT:-18081}
export SLOPPOD_URL=http://localhost:$port
api=$SLOPPOD_URL/api/v1
k() { kubectl --context "$ctx" -n sloppod "$@"; }
ctlbin=${SLOPPODCTL:-$root/target/debug/sloppodctl}
ctl() { "$ctlbin" "$@"; }
step() { printf '\n== %s\n' "$*"; }
fail() { printf 'FAIL: %s\n' "$*" >&2; exit 1; }
get() { curl -fsS "$api/$1"; }
post() { curl -fsS -X POST -H 'content-type: application/json' -d "${2:-"{}"}" "$api/$1"; }
# A message the mock answers by calling `tools` ([[name, input], ...]) in turn, then saying `say`; with `$3` true,
# its first answer is held until `mock release`.
script() {
  jq -rn --argjson tools "${2:-[]}" --arg say "$1" --argjson hold "${3:-false}" \
    '"e2e:" + ({tools: $tools, say: $say, hold: $hold} | tojson) + ":e2e"'
}
# Asks the mock `held` (how many answers it holds) or `release`s them.
mock() { k exec deploy/mock-model -- curl -fsS -X "$([[ $1 == release ]] && echo POST || echo GET)" "localhost:8000/e2e/$1"; }
bash_tool() { jq -nc --arg c "$1" '[["Bash", {command: $c, description: "e2e"}]]'; }
# Polls `$1` (a command) until it succeeds, for up to `$2` seconds.
until_ok() {
  local deadline=$((SECONDS + $2))
  until eval "$1" >/dev/null 2>&1; do
    ((SECONDS < deadline)) || return 1
    sleep 3
  done
}

forwarder=
forward() {
  [[ -n $forwarder ]] && kill "$forwarder" 2>/dev/null || true
  k port-forward svc/sloppod "$port:8080" >/dev/null 2>&1 &
  forwarder=$!
  until_ok 'get me' 60 || fail "the runtime isn't answering"
}
trap '[[ -n $forwarder ]] && kill $forwarder 2>/dev/null || true' EXIT

step "the scripted model"
script_changed=$(k create configmap mock-model --from-file="$here/mock-model.js" --dry-run=client -o yaml | k apply -f -)
k apply -f "$here/mock-model.yaml" >/dev/null
[[ $script_changed == *configured* ]] && k rollout restart deploy/mock-model >/dev/null
k rollout status deploy/mock-model --timeout 3m
forward
credential=$(get credentials | jq -r '[.[] | select(.kind == "endpoint" and .name == "e2e-mock")][0].id // empty')
if [[ -z $credential ]]; then
  credential=$(post credentials "$(jq -nc '{kind: "endpoint", name: "e2e-mock", secret: "e2e",
    config: {url: "http://mock-model:8000", models: ["mock"], context_windows: {mock: 200000}}}')" | jq -r .id)
fi
model=endpoint:$credential:mock
echo "$model"

step "a session starts on it and answers"
graph=$(post work/graphs "$(jq -nc --arg n "e2e $(date +%s)" '{name: $n}')" | jq -r .id)
item=$(post "work/graphs/$graph/items" '{"title": "e2e item"}' | jq -r .id)
# No packages: the egress step below grants them.
id=$(post sessions "$(jq -nc --arg p "$(script 'p{prompts}ng')" --arg m "$model" --arg g "$graph" \
  '{prompt: $p, title: "e2e", model: $m, grants: [{capability: "work", params: {graph: $g, level: "plan"}}]}')" | jq -r .id)
echo "$id"
until_ok "ctl log $id | grep -q p1ng" 600 || fail "the first message wasn't answered"
ctl log "$id" | tail -3
ctl wait "$id" --timeout 120

# The URL is put together in the shell: one in the message itself would be a link the user sent, which the session
# may fetch without a grant (#507).
curl_npm='host=registry.npmjs.org; curl -sS -o /dev/null -w "status=%{http_code}" --max-time 15 "https://$host/"; echo " exit=$?"'
step "egress is refused without a grant"
get "sessions/$id" | jq -c "[.grants[].capability]"
out=$(timeout 300 "$ctlbin" prompt "$id" "$(script 'egress {result}' "$(bash_tool "$curl_npm")")" --allow)
echo "$out" | tail -3
grep -q 'status=000 exit=6' <<<"$out" || fail "the name wasn't refused (6 is curl's for a name it couldn't resolve)"

step "and allowed once the session's request for it is approved"
ctl wait "$id" --timeout 120
tools=$(jq -nc '[["request_grant", {capability: "packages", reason: "e2e: npm is blocked"}]]')
out=$(timeout 300 "$ctlbin" prompt "$id" "$(script 'requested: {result}' "$tools")" --allow)
echo "$out" | tail -3
request=$(get "proposals?session=$id&status=pending" | jq -r '[.[] | select(.kind == "sloppod.grant.request")][0].id // empty')
[[ -n $request ]] || fail "no pending grant request"
ctl approve "$request" >/dev/null
until_ok "get proposals/$request | jq -e '.status == \"executed\"'" 60 || fail "the grant request wasn't carried out"
get "sessions/$id" | jq -e '[.grants[].capability] | index("packages")' >/dev/null || fail "packages wasn't granted"
ctl wait "$id" --timeout 120
retrying=${curl_npm/curl /curl --retry 10 --retry-delay 3 --retry-all-errors }
out=$(timeout 300 "$ctlbin" prompt "$id" "$(script 'egress {result}' "$(bash_tool "$retrying")")" --allow)
echo "$out" | tail -3
grep -q 'status=200' <<<"$out" || fail "egress was refused with the grant"

step "a proposal is made and decided"
ctl wait "$id" --timeout 120
tools=$(jq -nc --arg item "$item" '[["propose_work_plan", {changes: [{item: $item, action: "drop"}], reason: "e2e"}]]')
out=$(timeout 300 "$ctlbin" prompt "$id" "$(script 'proposed: {result}' "$tools")" --allow)
echo "$out" | tail -3
proposal=$(get "proposals?session=$id&status=pending" | jq -r '[.[] | select(.kind == "sloppod.work.plan")][0].id // empty')
[[ -n $proposal ]] || fail "no pending proposal"
ctl approve "$proposal" >/dev/null
until_ok "get proposals/$proposal | jq -e '.status == \"executed\"'" 60 || fail "the proposal wasn't carried out"
[[ $(get "work/items/$item" | jq -r .state) == dropped ]] || fail "the approved plan change wasn't made"

step "a sub-session reports"
ctl wait "$id" --timeout 120
task=$(script 'reported' '[["report_done", {"summary": "e2e child report"}]]')
tools=$(jq -nc --arg task "$task" --arg m "$model" \
  '[["spawn_session", {task: $task, title: "e2e child", model: $m, workspace: "fresh"}]]')
out=$(timeout 300 "$ctlbin" prompt "$id" "$(script 'spawned: {result}' "$tools")" --allow)
echo "$out" | tail -3
child=$(get sessions | jq -r --arg id "$id" '[.[] | select(.parent_id == $id)][0].id // empty')
[[ -n $child ]] || fail "no sub-session"
echo "$child"
report="get 'proposals?session=$child&status=executed' | jq -e '.[] | select(.kind == \"sloppod.session.report\" and .payload.summary == \"e2e child report\")'"
until_ok "$report" 600 || fail "the sub-session's report didn't reach its parent"

step "an uploaded file is in the workspace when the agent reads its link"
ctl wait "$id" --timeout 120
files=$(mktemp -d)
note="e2e upload $RANDOM$RANDOM"
echo "$note" >"$files/e2e note.txt"
out=$(timeout 300 "$ctlbin" prompt "$id" "$(script 'file: {result}' "$(bash_tool 'cat ~/uploads/e2e_note.txt')")" \
  --allow --file "$files/e2e note.txt")
echo "$out" | tail -3
grep -q "file: $note" <<<"$out" || fail "the agent didn't find the uploaded file at its link"

step "the session parks and wakes"
ctl wait "$id" --timeout 120
post "sessions/$id/park" >/dev/null
until_ok "get sessions/$id | jq -e '.phase == \"parked\"'" 120 || fail "the session didn't park"
out=$(timeout 600 "$ctlbin" prompt "$id" "$(script 'awake after {prompts}')" --allow)
echo "$out" | tail -3
grep -Eq 'awake after ([2-9]|[1-9][0-9])' <<<"$out" || fail "the session didn't wake with its conversation"

step "the runtime restarts mid-turn"
ctl wait "$id" --timeout 120
# The model's first answer is held while the runtime restarts, and let go once the old runtime is stopping: it lets
# that answer finish before it exits, and the turn's next requests can only go to the new one, once the session's
# link is back. (A slow command wouldn't hold the turn open: Claude Code moves one to the background after 15 seconds.)
selector=app.kubernetes.io/name=sloppod,app.kubernetes.io/component=runtime
old=$(k get pod -l "$selector" -o jsonpath='{.items[0].metadata.name}')
timeout 600 "$ctlbin" prompt "$id" "$(script 'carried on: {result}' "$(bash_tool 'echo slept')" true)" --allow >/dev/null 2>&1 &
until_ok "mock held | jq -e '.held > 0'" 120 || fail "the model wasn't asked"
k rollout restart deploy/sloppod >/dev/null
until_ok "k get pod $old -o jsonpath='{.metadata.deletionTimestamp}' | grep -q ." 60 || fail "the runtime wasn't stopped"
sleep 2
mock release >/dev/null
k rollout status deploy/sloppod --timeout 5m
forward
until_ok "ctl log $id | grep -q 'carried on: slept'" 300 || fail "the turn didn't carry on after the restart"

step "clean up"
curl -fsS -X DELETE "$api/sessions/$id" >/dev/null
curl -fsS -X DELETE "$api/work/graphs/$graph" >/dev/null
echo PASS
