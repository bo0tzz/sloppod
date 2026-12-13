#!/usr/bin/env bash
# End-to-end tests on the kind cluster from up.sh + deploy.sh, against a scripted model (#477): no Claude account,
# GitHub App or model calls needed. It runs dev/mock-model.js in the cluster as an endpoint, starts a real session on
# it, and has the session go through what the mock scripts: answering, egress with and without a grant, a request the
# authorizer decides (ext_authz, through the session's Envoy listener) and its access log, a proposal
# decided, a sub-session's report, an uploaded file read at its link, parking and waking, a port it serves opened
# through its preview host (ADR 34; in Chromium too, by dev/e2e-browser.mjs: no service worker registers there), a file
# it shows served live and from its copy once parked, waits (#72) for a time, for news, for a signed webhook delivery
# and for a check (dev/checks), a pull request the user asks for changes on lines of its diff and its session sends
# back (#52), signing in to OAuth-only MCP servers (dev/mock-oauth.js: discovery, CIMD, dynamic
# registration and a client given by hand, a refresh and a revoked refresh token), a session on a fake repository
# whose tools the runtime's installer Job installs into the tool store for real (dev/e2e-repo, which the mock serves as
# a git host, into a store of the run's own), and a runtime restart in the middle
# of a turn. CI runs it on pull requests. It adds an
# endpoint credential `e2e-mock` for the user if they have none, and deletes the sessions and work graph it made. For the
# waits it sets the runtime's `SLOPPOD_WAIT_MIN`, `SLOPPOD_WAIT_CHECK_EVERY_MIN`, `SLOPPOD_WAIT_CHECK_TIMEOUT`,
# `SLOPPOD_WAIT_PARK_AFTER` and `SLOPPOD_WAIT_TICK` to seconds, gives the runtime's tool store claims to the run's own
# (dev/e2e-tool-store.yaml), points `SLOPPOD_GITHUB_API` at the mock's fake GitHub, `SLOPPOD_GIT_BASE` at the mock's
# repository and `SLOPPOD_EGRESS_PODS` at the mock's pod, and sets `SLOPPOD_PUBLIC_URL` and
# `SLOPPOD_OAUTH_INSECURE_HTTP`, putting them back at the end. The run takes the deployment over while it lasts: it's
# for the dev cluster up.sh and deploy.sh made, not one other sessions are using (a session placed meanwhile gets the
# run's settings too). The session on the fake repository is granted its repository with a `github-user` token of the
# fake GitHub's (`e2e-token`), so the installer's Job is given none of the fake GitHub's tokens. It adds a GitHub App
# `e2e-app` (the fake GitHub's one installation, on `e2e/repo`), which the webhook and pull request steps run as, and
# are skipped for a user who has an App of their own.
set -euo pipefail

name=${SLOPPOD_KIND_NAME:-sloppod}
ctx=kind-$name
here=$(cd "$(dirname "$0")" && pwd)
root=$(dirname "$here")
port=${SLOPPOD_E2E_PORT:-18081}
# The fake repository as a session clones it: the mock's Service. A session reaches the mock's pod by its identity
# (`SLOPPOD_EGRESS_PODS` below): a host's DNS rules don't select Cilium's own endpoints.
git_base=http://mock-model.sloppod.svc:8000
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
mock() { k exec deploy/mock-model -- curl -fsS -X "$([[ $1 == release || $1 == push ]] && echo POST || echo GET)" "localhost:8000/e2e/$1"; }
bash_tool() { jq -nc --arg c "$1" '[["Bash", {command: $c, description: "e2e"}]]'; }
# Polls `$1` (a command) until it succeeds, for up to `$2` seconds.
until_ok() {
  local deadline=$((SECONDS + $2))
  until eval "$1" >/dev/null 2>&1; do
    ((SECONDS < deadline)) || return 1
    sleep 3
  done
}

# The run's own tool store (dev/e2e-tool-store.yaml), emptied first, dotfiles and all: a store serves every session
# that mounts it, so a run's real installs mustn't land in the dev cluster's, and a rerun mustn't find them there (or,
# worse, the installer's records of them without the binaries, which it would serve as `InStore`) and skip the install
# that is the run's point. deploy.sh makes the cluster's directories the same way; these are the run's alone.
e2e_store() {
  docker exec "$name-control-plane" sh -c 'mkdir -p /var/local/sloppod/e2e-tool-store \
    /var/local/sloppod/e2e-tool-store-cache && chown 1000:1000 /var/local/sloppod/e2e-tool-store \
    /var/local/sloppod/e2e-tool-store-cache && find /var/local/sloppod/e2e-tool-store \
    /var/local/sloppod/e2e-tool-store-cache -mindepth 1 -delete'
  k apply -f "$here/e2e-tool-store.yaml" >/dev/null
}

forwarder=
forward() {
  [[ -n $forwarder ]] && kill "$forwarder" 2>/dev/null || true
  k port-forward svc/sloppod "$port:8080" >/dev/null 2>&1 &
  forwarder=$!
  until_ok 'get me' 60 || fail "the runtime isn't answering"
}
restore_env() { :; }
# Credentials this run made are its own to take away: an App left behind would look like the user's own to the next
# run, which would then skip the webhook and pull request steps, and a user token left behind keeps reaching e2e/repo
# once the runtime reads real GitHub again. One the run reused is the user's, and stays.
app_created=
cleanup_app() {
  [[ -n ${app_created:-} ]] || return 0
  curl -fsS -X DELETE "$api/credentials/$app_created" >/dev/null 2>&1
}
token_created=
cleanup_token() {
  [[ -n ${token_created:-} ]] || return 0
  curl -fsS -X DELETE "$api/credentials/$token_created" >/dev/null 2>&1
}
previews_forwarder=
# The credentials first, while the runtime's port is still forwarded, and the port last, after the settings are put
# back. A run that stops early still says here what it leaves behind.
trap 'cleanup_app || echo "the e2e-app credential $app_created could not be deleted: it stays" >&2; cleanup_token || echo "the e2e-token credential $token_created could not be deleted: it stays" >&2; [[ -n $forwarder ]] && { kill $forwarder 2>/dev/null || true; }; [[ -n $previews_forwarder ]] && { kill $previews_forwarder 2>/dev/null || true; }; restore_env' EXIT

step "the scripted model"
# The mock serves the fake repository too, from dev/e2e-repo beside its script: one commit of that directory's
# `mise.toml` and `mise.lock`, which a session's clone of it gets.
script_changed=$(k create configmap mock-model \
  --from-file="$here/mock-model.js" --from-file="$here/e2e-repo/mise.toml" --from-file="$here/e2e-repo/mise.lock" \
  --dry-run=client -o yaml | k apply -f -)
k apply -f "$here/mock-model.yaml" >/dev/null
[[ $script_changed == *configured* ]] && k rollout restart deploy/mock-model >/dev/null
k rollout status deploy/mock-model --timeout 3m
e2e_store
oauth_changed=$(k create configmap mock-oauth --from-file="$here/mock-oauth.js" --dry-run=client -o yaml | k apply -f -)
k apply -f "$here/mock-oauth.yaml" >/dev/null
[[ $oauth_changed == *configured* ]] && k rollout restart deploy/mock-oauth >/dev/null
k rollout status deploy/mock-oauth --timeout 3m
# Waits (#72) need timers and checks of seconds rather than 10 and 15 minutes, a waiting session parked after seconds
# rather than a minute, the runtime looking for both every few seconds, and GitHub's API faked by the mock, all put
# back at the end. Signing in to OAuth-only servers (ADR 21) needs a public URL, which is never
# fetched here: the script plays the browser, and dev/mock-oauth.js is a plain-http authorization server.
public=https://sloppod.e2e.invalid
oauth=http://mock-oauth:8000
env_before() { k get deploy sloppod -o jsonpath="{.spec.template.spec.containers[0].env[?(@.name==\"$1\")].value}"; }
min_before=$(env_before SLOPPOD_WAIT_MIN)
every_before=$(env_before SLOPPOD_WAIT_CHECK_EVERY_MIN)
timeout_before=$(env_before SLOPPOD_WAIT_CHECK_TIMEOUT)
park_before=$(env_before SLOPPOD_WAIT_PARK_AFTER)
tick_before=$(env_before SLOPPOD_WAIT_TICK)
store_before=$(env_before SLOPPOD_TOOL_STORE_CLAIM)
cache_before=$(env_before SLOPPOD_TOOL_STORE_CACHE_CLAIM)
git_base_before=$(env_before SLOPPOD_GIT_BASE)
egress_pods_before=$(env_before SLOPPOD_EGRESS_PODS)
# `NAME=value` to put it back, `NAME-` to remove one that wasn't set.
env_back() { if [[ -n $2 ]]; then echo "$1=$2"; else echo "$1-"; fi; }
restore_env() {
  k set env deploy/sloppod SLOPPOD_GITHUB_API- SLOPPOD_PUBLIC_URL- SLOPPOD_OAUTH_INSECURE_HTTP- \
    "$(env_back SLOPPOD_WAIT_PARK_AFTER "$park_before")" "$(env_back SLOPPOD_WAIT_TICK "$tick_before")" \
    "$(env_back SLOPPOD_TOOL_STORE_CLAIM "$store_before")" \
    "$(env_back SLOPPOD_TOOL_STORE_CACHE_CLAIM "$cache_before")" \
    "$(env_back SLOPPOD_GIT_BASE "$git_base_before")" \
    "$(env_back SLOPPOD_EGRESS_PODS "$egress_pods_before")" \
    "SLOPPOD_WAIT_MIN=${min_before:-10m}" "SLOPPOD_WAIT_CHECK_EVERY_MIN=${every_before:-15m}" \
    "SLOPPOD_WAIT_CHECK_TIMEOUT=${timeout_before:-10s}" >/dev/null 2>&1 || true
}
# A check's run times out after 2 seconds, and checks run every 5 seconds at the most often, which leaves room for one
# run's wasm call before the next. The session on the fake repository reaches the mock's pod by its identity, on the
# one port the mock listens on, and clones the repository from its Service.
egress_pods='[{"namespace": "sloppod", "labels": {"app": "mock-model"}, "port": 8000}]'
k set env deploy/sloppod SLOPPOD_GITHUB_API=http://mock-model:8000/github "SLOPPOD_GIT_BASE=$git_base" \
  "SLOPPOD_EGRESS_PODS=$egress_pods" SLOPPOD_WAIT_MIN=10s \
  SLOPPOD_WAIT_CHECK_EVERY_MIN=5s SLOPPOD_WAIT_CHECK_TIMEOUT=2s SLOPPOD_WAIT_PARK_AFTER=5s SLOPPOD_WAIT_TICK=2s \
  "SLOPPOD_PUBLIC_URL=$public" SLOPPOD_OAUTH_INSECURE_HTTP=true \
  SLOPPOD_TOOL_STORE_CLAIM=sloppod-e2e-tool-store SLOPPOD_TOOL_STORE_CACHE_CLAIM=sloppod-e2e-tool-store-cache >/dev/null
k rollout status deploy/sloppod --timeout 5m
forward
# The token the session on the fake repository is granted its repository by: one of the user's (`github-user`), which
# the fake GitHub serves through `/user` and `/user/repos`. A fine-grained token's shape (`github_pat_`) is checked
# before the fake GitHub is asked anything. Not the App's: a grant made as the App leaves the installer's Job a token
# minted from the fake GitHub, and mise's calls to the real GitHub refuse it (401). The installer's own token comes from
# the owner's default App, which this doesn't change: a user with an App of their own mints one from the fake GitHub
# too, so the fixture is for a user without one, as the webhook and pull request steps already are.
token=$(get credentials | jq -r '[.[] | select(.kind == "github-user" and .name == "e2e-token")][0].id // empty')
if [[ -z $token ]]; then
  token=$(post credentials '{"kind": "github-user", "name": "e2e-token", "secret": "github_pat_e2e_user_token"}' | jq -r .id)
  token_created=$token
fi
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

step "the session mounts the tool store read-only"
# dev/values.yaml turns the store on, on a hostPath volume deploy.sh makes (dev/tool-store.yaml). The e2e sessions have no
# repository, so nothing asks the installer here: this checks the mount, and that mise is pointed at the session's view
# of the store.
store_check='echo "shared=$MISE_SHARED_INSTALL_DIRS"; test -d "$MISE_SHARED_INSTALL_DIRS" && echo view=made; awk "\$5 == \"/opt/sloppod/tool-store\" { print \"mount=\" \$6 }" /proc/self/mountinfo'
out=$(timeout 300 "$ctlbin" prompt "$id" "$(script 'store {result}' "$(bash_tool "$store_check")")" --allow)
echo "$out" | tail -3
grep -q 'shared=/workspace/home/.local/share/sloppod/tool-store' <<<"$out" && grep -q 'view=made' <<<"$out" ||
  fail "mise isn't pointed at the view of the tool store"
grep -Eq 'mount=ro(,|$)' <<<"$out" || fail "the tool store isn't mounted read-only"
ctl wait "$id" --timeout 120

step "a session on the fake repository gets its tools installed into the store"
# This is the one step that has a real install run in the runtime's installer Job, from GitHub, into the store: the
# fake repository (dev/e2e-repo) is served by the mock, and the session is granted it under the fake GitHub's name
# (`e2e/repo`), so its grant, its clone URL and the runtime's GitHub calls all name the same one. The mock's pod is
# one sessions reach (`SLOPPOD_EGRESS_PODS`, set above): a session reaches only what its grants, its user's hosts and
# the deployment name, and the clone happens as its pod starts, so that has to be in place before the session is made.
tool_check='set -e
for tool in sops age; do
  where=$(mise which $tool)
  echo "from-store $tool=$where real=$(readlink -f "$where")"
done
sops --version
age --version'
id2=$(post sessions "$(jq -nc --arg p "$(script 'ready {prompts}')" --arg m "$model" --arg t "$token" \
  '{prompt: $p, title: "e2e tool store", model: $m,
    grants: [{capability: "repo", params: {repo: "e2e/repo"}, credential: $t}]}')" | jq -r .id)
echo "$id2"
# The session's first answer comes after its pod has started, which is after the installer answered: what it locks
# installs before it, not in the background.
until_ok "ctl log $id2 | grep -q 'ready 1'" 900 || fail "the session on the fake repository didn't answer"
out=$(timeout 600 "$ctlbin" prompt "$id2" "$(script 'tools {result}' "$(bash_tool "$tool_check")")" --allow)
echo "$out" | tail -3
# Both run from the store: mise resolves them to the session's view of it, which links into what the installer wrote
# into it, and the store is read-only to the session. The versions come from the fixture itself, so a Renovate bump of
# it needs no change here.
locked() { sed -n "s/^$1 = \"\(.*\)\"$/\1/p" "$here/e2e-repo/mise.toml"; }
sops_version=$(locked sops)
age_version=$(locked age)
[[ -n $sops_version && -n $age_version ]] || fail "the fixture's mise.toml doesn't name sops and age"
grep -q "from-store sops=.* real=/opt/sloppod/tool-store/sops/$sops_version/" <<<"$out" ||
  fail "sops isn't the store's: $out"
grep -q "from-store age=.* real=/opt/sloppod/tool-store/age/$age_version/" <<<"$out" ||
  fail "age isn't the store's: $out"
grep -q "sops $sops_version" <<<"$out" || fail "sops --version: $out"
grep -q "v$age_version" <<<"$out" || fail "age --version: $out"
# Nothing the repository locks was refused, or the session would be running without it (ADR 12).
get "sessions/$id2" | jq -e '.tools_problem == null' >/dev/null ||
  fail "the installer refused a tool: $(get "sessions/$id2" | jq -r .tools_problem)"
ctl wait "$id2" --timeout 120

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

step "a policy's host is decided by the authorizer"
# npm is a direct host, which never reaches Envoy's ext_authz. github.com, with the grant, goes through the listener,
# so its refusal has to come from the authorizer; Envoy answers 503 when it can't reach one (no endpoints for it).
ctl wait "$id" --timeout 120
github=$(post "sessions/$id/grants" '{"capability": "github"}' | jq -r '.grants[] | select(.capability == "github") | .id')
curl_github='host=github.com; curl -sS -X POST -w " status=%{http_code}" --retry 10 --retry-delay 3 --retry-all-errors --max-time 15 "https://$host/e2e/repo"; echo " exit=$?"'
out=$(timeout 300 "$ctlbin" prompt "$id" "$(script 'authz {result}' "$(bash_tool "$curl_github")")" --allow)
echo "$out" | tail -3
grep -q 'POST /e2e/repo on github.com is refused' <<<"$out" && grep -q 'status=403' <<<"$out" ||
  fail "the authorizer didn't decide a request to github.com"
curl -fsS -X DELETE "$api/sessions/$id/grants/$github" >/dev/null

step "the listener's access log reaches the runtime"
# Envoy sends its entries every second; the runtime logs each one it decodes with the labels the authorizer stamped on
# it, so the refusal above shows up with what decided it and its status. The logs are captured in a variable before
# matching, so a match that stops reading early can't fail the pipe, and nothing is left on disk.
runtime_logs() { runtime_log=$(k logs deploy/sloppod --since=15m); }
logged='runtime_logs && grep "an egress request" <<<"$runtime_log" | grep "sloppod.egress.decided_by=github" |
  grep "sloppod.egress.decision=deny" | grep "sloppod.egress.status=4xx" | grep "seconds=" >/dev/null'
until_ok "$logged" 60 || fail "the refusal's access-log entry didn't reach the runtime with its labels"
runtime_logs || fail "reading the runtime's logs"
if grep -q "reading the listeners' access log" <<<"$runtime_log"; then
  fail "the runtime couldn't read the listeners' access log"
fi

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
out=$(timeout 300 "$ctlbin" prompt "$id" "$(script 'file: {result}' "$(bash_tool 'cat {file}')")" \
  --allow --file "$files/e2e note.txt")
echo "$out" | tail -3
grep -q "file: $note" <<<"$out" || fail "the agent didn't find the uploaded file at its link"

step "the session parks and wakes"
ctl wait "$id" --timeout 120
post "sessions/$id/park" >/dev/null
until_ok "get sessions/$id | jq -e '.phase == \"parked\"'" 120 || fail "the session didn't park"
# Its supervisor's report as the pod stopped reached the runtime through the fence parking puts up (ADR 25): what
# archiving goes by.
final="k exec deploy/postgres -- psql -U sloppod -tAc \"select checkouts_final from sessions where id = '$id'\" | grep -qx t"
until_ok "$final" 120 || fail "the parked session has no final checkout report"
out=$(timeout 600 "$ctlbin" prompt "$id" "$(script 'awake after {prompts}')" --allow)
echo "$out" | tail -3
grep -Eq 'awake after ([2-9]|[1-9][0-9])' <<<"$out" || fail "the session didn't wake with its conversation"

step "a port the session serves opens through its preview host, after a login"
ctl wait "$id" --timeout 120
# The session image has node, not python: a server on localhost only, as dev servers bind by default. It also serves a
# valid service worker at /sw.js, so only the runtime's refusal keeps the browser half from registering one.
server="nohup node -e \"require('http').createServer((q, s) => q.url == '/sw.js' ? (s.setHeader('content-type', 'text/javascript'), s.end('self.onfetch = () => {}')) : s.end('e2e preview from ' + q.headers.host)).listen(8765, '127.0.0.1')\" >/dev/null 2>&1 & sleep 1; echo started"
out=$(timeout 300 "$ctlbin" prompt "$id" "$(script 'serving: {result}' "$(bash_tool "$server")")" --allow)
echo "$out" | tail -2
url=$(post "sessions/$id/previews" '{"port": 8765, "path": "/hello"}' | jq -r .url)
host=${url#https://}
host=${host%%/*}
[[ $host == "$(tr -d - <<<"$id" | cut -c1-12)-8765.preview.localhost" ]] || fail "unexpected preview host $host"
k port-forward deploy/sloppod 18082:8082 >/dev/null 2>&1 &
previews_forwarder=$!
until_ok "curl -sS -o /dev/null http://localhost:18082/" 30 || fail "the previews port isn't answering"
landed=$(curl -sS -o /dev/null -D - -H "Host: $host" "http://localhost:18082/${url#https://*/}")
grep -qi '^location: /hello' <<<"$landed" || fail "the login didn't land: $landed"
cookie=$(grep -i '^set-cookie: __Host-sloppod-preview=' <<<"$landed" | sed 's/^[^:]*: //; s/;.*//')
[[ -n $cookie ]] || fail "no login cookie: $landed"
until_ok "curl -fsS -H 'Host: $host' -H 'Cookie: $cookie' http://localhost:18082/hello | grep -q 'e2e preview from localhost:8765'" 60 \
  || fail "the session's server wasn't reached: $(curl -sS -H "Host: $host" -H "Cookie: $cookie" http://localhost:18082/hello)"
csp=$(curl -fsS -o /dev/null -D - -H "Host: $host" -H "Cookie: $cookie" http://localhost:18082/hello | grep -i '^content-security-policy:')
grep -q "frame-ancestors http://localhost:$port" <<<"$csp" || fail "no preview policy: $csp"
code=$(curl -sS -o /dev/null -w '%{http_code}' -H "Host: $host" http://localhost:18082/hello)
[[ $code == 403 ]] || fail "a request without the login got $code"
# In a browser (ADR 34): an app's service worker can't register on the preview host, and a later login there still
# lands. CI requires it (SLOPPOD_E2E_BROWSER=1); elsewhere it runs when the UI's Playwright and its Chromium are
# installed, and skips otherwise.
if command -v node >/dev/null; then
  node "$here/e2e-browser.mjs" "$api/sessions/$id/previews" 18082 || fail "the preview host in a browser"
elif [[ ${SLOPPOD_E2E_BROWSER:-} == 1 ]]; then
  fail "no node for the browser half, which SLOPPOD_E2E_BROWSER=1 requires"
else
  echo "skipped the browser half: no node"
fi
kill "$previews_forwarder" 2>/dev/null || true
previews_forwarder=

step "a file the session shows is served live, and from its copy once parked"
ctl wait "$id" --timeout 120
# A one-pixel PNG the agent writes, then shows.
pixel='iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR4nGP4z8DwHwAFAAH/iZk9HQAAAABJRU5ErkJggg=='
tools=$(jq -nc --arg c "echo $pixel | base64 -d > e2e-shown.png && echo written" \
  '[["Bash", {command: $c, description: "e2e"}], ["show_user", {path: "e2e-shown.png", title: "e2e shown"}]]')
out=$(timeout 300 "$ctlbin" prompt "$id" "$(script 'shown: {result}' "$tools")" --allow)
echo "$out" | tail -2
shown=$(get "sessions/$id/shown" | jq -r '[.[] | select(.title == "e2e shown")][0].id // empty')
[[ -n $shown ]] || fail "no shown record: $(get "sessions/$id/shown")"
shown_file() { curl -fsS -D "$1" -o "$2" "$api/sessions/$id/shown/$shown${3:-}"; }
shown_dir=$(mktemp -d)
shown_file "$shown_dir/live.h" "$shown_dir/live.png" || fail "the shown image wasn't served"
grep -qi '^content-type: image/png' "$shown_dir/live.h" || fail "not served as a PNG: $(cat "$shown_dir/live.h")"
grep -qi "^content-security-policy: default-src 'none'; sandbox" "$shown_dir/live.h" || fail "no sandbox policy"
[[ $(base64 -w0 <"$shown_dir/live.png") == "$pixel" ]] || fail "the shown image's bytes differ"
! grep -qi '^sloppod-copy-read-at:' "$shown_dir/live.h" || fail "a live read was served as a copy"
post "sessions/$id/park" >/dev/null
until_ok "get sessions/$id | jq -e '.phase == \"parked\"'" 120 || fail "the session didn't park"
shown_file "$shown_dir/copy.h" "$shown_dir/copy.png" '?download' || fail "the parked session's copy wasn't served"
grep -qi '^sloppod-copy-read-at:' "$shown_dir/copy.h" || fail "the copy didn't say when it was read"
grep -qi '^content-disposition: attachment' "$shown_dir/copy.h" || fail "the download isn't an attachment"
[[ $(base64 -w0 <"$shown_dir/copy.png") == "$pixel" ]] || fail "the copy's bytes differ"
rm -rf "$shown_dir"
# Up again for the steps after, which wait for it to be idle.
post "sessions/$id/wake" >/dev/null
until_ok "get sessions/$id | jq -e '.phase != \"parked\"'" 120 || fail "the session didn't wake"


# The id in a `wait_for` result, "Waiting (wait <id>) …".
wait_id() { grep -o 'wait [0-9a-f-]\{36\}' <<<"$1" | head -1 | cut -d' ' -f2; }
phase_is() { get "sessions/$id" | jq -e --arg p "$1" '.phase == $p' >/dev/null; }
open_waits() { get "sessions/$id/waits" | jq length; }

step "a time wait parks the session, and its timer wakes it"
ctl wait "$id" --timeout 120
tools=$(jq -nc '[["wait_for", {reason: "e2e: a few seconds", until: "30s"}]]')
out=$(timeout 300 "$ctlbin" prompt "$id" "$(script 'waiting: {result}' "$tools")" --allow)
echo "$out" | tail -3
timer=$(wait_id "$out")
[[ -n $timer ]] || fail "wait_for didn't set a wait"
until_ok "phase_is parked" 240 || fail "the waiting session didn't park"
until_ok "ctl log $id | grep -q 'your wait $timer (\"e2e: a few seconds\") fired: its timer ran out'" 300 || fail "the timer didn't wake the session"
until_ok "! phase_is parked" 120 || fail "the session wasn't woken"
[[ $(open_waits) == 0 ]] || fail "the wait that fired is still open"
get "sessions/$id" | jq -e '.condition_wakes >= 1' >/dev/null || fail "the wake wasn't counted"

step "news wakes a waiting session, which leaves the wait armed and parks again, until stop_waiting"
ctl wait "$id" --timeout 120
news_item=$(post "work/graphs/$graph/items" '{"title": "e2e item for news"}' | jq -r .id)
tools=$(jq -nc --arg item "$news_item" \
  '[["propose_work_plan", {changes: [{item: $item, action: "drop"}], reason: "e2e"}], ["wait_for", {reason: "e2e: armed", until: "30m"}]]')
out=$(timeout 300 "$ctlbin" prompt "$id" "$(script 'armed: {result}' "$tools")" --allow)
echo "$out" | tail -3
armed=$(wait_id "$out")
[[ -n $armed ]] || fail "wait_for didn't set a wait"
# A pending proposal doesn't hold it up: its outcome wakes it anyway.
until_ok "phase_is parked" 240 || fail "the waiting session didn't park with a proposal pending"
news=$(get "proposals?session=$id&status=pending" | jq -r '[.[] | select(.kind == "sloppod.work.plan")][0].id // empty')
[[ -n $news ]] || fail "no pending proposal"
ctl reject "$news" --reason "e2e: news" >/dev/null
until_ok "! phase_is parked" 120 || fail "the rejection didn't wake the session"
until_ok "phase_is parked" 300 || fail "the session didn't park again for its wait"
get "sessions/$id/waits" | jq -e --arg w "$armed" '[.[].id] == [$w]' >/dev/null || fail "the news ended the wait"
out=$(timeout 600 "$ctlbin" prompt "$id" "$(script 'stopped: {result}' "$(jq -nc --arg w "$armed" '[["stop_waiting", {id: $w}]]')")" --allow)
echo "$out" | tail -3
[[ $(open_waits) == 0 ]] || fail "stop_waiting left the wait open"

step "an event wait fires at a signed webhook delivery its filter matches, and not at one it doesn't"
if get credentials | jq -e '[.[] | select(.kind == "github-app")] | length > 0' >/dev/null; then
  # Its webhook secret would have to change; the waits' own tests cover this.
  echo "skipped: the user has a GitHub App of their own"
else
  # The App the webhook and pull request steps run as: the fake GitHub's one installation, on e2e/repo.
  key=$(openssl genrsa -traditional 2048 2>/dev/null)
  app=$(post credentials "$(jq -nc --arg key "$key" '{kind: "github-app", name: "e2e-app", config: {app_id: "1"}, secret: $key}')" | jq -r .id)
  app_created=$app
  webhook_secret=e2e-webhook-secret
  curl -fsS -X PUT -H 'content-type: application/json' -d "{\"secret\": \"$webhook_secret\"}" "$api/credentials/$app/webhook-secret" >/dev/null
  post "sessions/$id/repos" '{"repo": "e2e/repo"}' >/dev/null
  # As GitHub sends one, from the App's own webhook.
  deliver() {
    local body signature
    body=$(jq -nc --arg action "$2" '{action: $action, repository: {full_name: "e2e/repo", html_url: "https://github.com/e2e/repo"},
      issue: {number: 7, html_url: "https://github.com/e2e/repo/issues/7"}, sender: {login: "e2e"}}')
    signature=$(printf '%s' "$body" | openssl dgst -sha256 -hmac "$webhook_secret" | sed 's/^.*= //')
    curl -fsS -X POST "$SLOPPOD_URL/webhooks/github" -H 'content-type: application/json' \
      -H "X-GitHub-Event: $1" -H "X-GitHub-Delivery: e2e-$(date +%s%N)" -H "X-Hub-Signature-256: sha256=$signature" \
      -H 'X-GitHub-Hook-Installation-Target-Type: integration' -H 'X-GitHub-Hook-Installation-Target-ID: 1' -d "$body"
  }
  ctl wait "$id" --timeout 120
  tools=$(jq -nc '[["wait_for", {reason: "e2e: issue 7 to close",
    events: [{event: "issues", repo: "e2e/repo", filter: "payload.action == '"'closed'"' && payload.issue.number == 7"}]}]]')
  out=$(timeout 300 "$ctlbin" prompt "$id" "$(script 'listening: {result}' "$tools")" --allow)
  echo "$out" | tail -3
  event_wait=$(wait_id "$out")
  [[ -n $event_wait ]] || fail "wait_for didn't set an event wait"
  until_ok "phase_is parked" 240 || fail "the waiting session didn't park"
  deliver issues reopened
  sleep 10
  phase_is parked || fail "a delivery the filter doesn't match woke the session"
  [[ $(open_waits) == 1 ]] || fail "a delivery the filter doesn't match ended the wait"
  deliver issues closed
  until_ok "ctl log $id | grep -q 'your wait $event_wait (\"e2e: issue 7 to close\") fired: a .issues. event (action .closed.) came on e2e/repo'" 120 ||
    fail "the matching delivery didn't wake the session"
  [[ $(open_waits) == 0 ]] || fail "the wait an event fired is still open"

  step "the user asks for changes on lines of a pull request's diff, and the session sends it back"
  ctl wait "$id" --timeout 120
  tools=$(jq -nc '[["propose_pull_request", {title: "e2e change", body: "e2e"}]]')
  out=$(timeout 300 "$ctlbin" prompt "$id" "$(script 'proposed: {result}' "$tools")" --allow)
  echo "$out" | tail -3
  pr=$(get "proposals?session=$id&status=pending" | jq -r '[.[] | select(.kind == "github.pr.create")][0].id // empty')
  [[ -n $pr ]] || fail "no pending pull request"
  get "proposals/$pr" | jq -e '.diff | contains("+++ b/e2e.txt")' >/dev/null || fail "the pull request's diff isn't there"
  version=$(get "proposals/$pr" | jq -r .version)
  asked=$(jq -nc '{note: "e2e: tidy it", comments: [{path: "e2e.txt", side: "new", line: 1, end_line: 2, body: "e2e: say hello", suggestion: "hello"}]}')
  post "proposals/$pr/request-changes?seen=$version" "$asked" | jq -e '.status == "changes_requested"' >/dev/null ||
    fail "requesting changes didn't hold the pull request"
  until_ok "ctl log $id | grep -q 'the user asks for changes to your proposal $pr'" 120 || fail "the session wasn't told"
  ctl log "$id" | grep -q '\[c1\] e2e.txt:1-2:' || fail "the notice doesn't give the comment at its lines"
  pushed=$(mock push | jq -r .sha)
  ctl wait "$id" --timeout 120
  tools=$(jq -nc --arg pr "$pr" '[["request_review", {id: $pr, replies: "c1: e2e done"}]]')
  out=$(timeout 300 "$ctlbin" prompt "$id" "$(script 'sent back: {result}' "$tools")" --allow)
  echo "$out" | tail -3
  grep -q "back with the user, with your replies" <<<"$out" || fail "request_review didn't send it back to the user"
  get "proposals/$pr" | jq -e --arg sha "$pushed" '.status == "pending" and .payload.head_sha == $sha' >/dev/null ||
    fail "it isn't pending at the pushed commit"
  get "proposals/$pr/change-requests" | jq -e 'length == 1 and .[0].replies == "c1: e2e done" and .[0].answered_at != null
    and .[0].comments[0].id == "c1"' >/dev/null || fail "the request for changes doesn't hold the replies"
  post "proposals/$pr/reject" '{"reason": "e2e"}' >/dev/null
fi
step "a check's first run says how it went: refused a host no grant reaches, and timed out"
# dev/checks' modules, written into the workspace as the agent would build them: not /tmp, which a pod that parked
# and woke has lost.
write_modules=""
for m in wake slow denied; do
  write_modules+="printf %s '$(base64 -w0 "$here/checks/$m.wasm")' | base64 -d > e2e-checks/$m.wasm; "
done
ctl wait "$id" --timeout 120
out=$(timeout 300 "$ctlbin" prompt "$id" "$(script 'wrote: {result}' "$(bash_tool "mkdir -p e2e-checks; ${write_modules}ls e2e-checks")")" --allow)
tools=$(jq -nc '[["wait_for", {reason: "e2e: denied", check: {module: "e2e-checks/denied.wasm", every: "1m"}}]]')
out=$(timeout 300 "$ctlbin" prompt "$id" "$(script 'checking: {result}' "$tools")" --allow)
echo "$out" | tail -3
denied=$(wait_id "$out")
[[ -n $denied ]] || fail "wait_for didn't set a wait with a check"
grep -q 'its first run, just now, failed: GET https://example.com/ was refused (403): sloppod: no request policy for example.com' <<<"$out" ||
  fail "the check's request to a host outside its grants wasn't refused"
get "sessions/$id/waits" | jq -e --arg w "$denied" '.[] | select(.id == $w) | .check.failures == 1 and (.check.runs[0].error | test("no request policy"))' >/dev/null ||
  fail "the failed run wasn't kept on the wait"
out=$(timeout 600 "$ctlbin" prompt "$id" "$(script 'stopped: {result}' "$(jq -nc --arg w "$denied" '[["stop_waiting", {id: $w}]]')")" --allow)
[[ $(open_waits) == 0 ]] || fail "stop_waiting left the wait open"

step "a check wakes a parked session once a run says so"
tools=$(jq -nc '[["wait_for", {reason: "e2e: a release", check: {module: "e2e-checks/wake.wasm", every: "30s"}}]]')
out=$(timeout 300 "$ctlbin" prompt "$id" "$(script 'checking: {result}' "$tools")" --allow)
echo "$out" | tail -3
woke=$(wait_id "$out")
[[ -n $woke ]] || fail "wait_for didn't set a wait with a check"
grep -q "its first run, just now, already said to wake: e2e: it's out" <<<"$out" || fail "wait_for didn't say what the first run said"
until_ok "phase_is parked" 240 || fail "the session waiting on a check didn't park"
until_ok "ctl log $id | grep -q 'your wait $woke (\"e2e: a release\") fired: its check said to wake: e2e: it.s out'" 300 ||
  fail "the check didn't wake the session"
until_ok "! phase_is parked" 120 || fail "the session wasn't woken"
[[ $(open_waits) == 0 ]] || fail "the wait its check fired is still open"

step "three failed runs in a row end a check's wait and wake the session with the error"
ctl wait "$id" --timeout 120
tools=$(jq -nc '[["wait_for", {reason: "e2e: slow", check: {module: "e2e-checks/slow.wasm", every: "10s"}}]]')
out=$(timeout 300 "$ctlbin" prompt "$id" "$(script 'checking: {result}' "$tools")" --allow)
echo "$out" | tail -3
slow=$(wait_id "$out")
[[ -n $slow ]] || fail "wait_for didn't set a wait with a check"
grep -q 'its first run, just now, failed: it took longer than' <<<"$out" || fail "the first run didn't time out"
until_ok "phase_is parked" 240 || fail "the session waiting on a check didn't park"
until_ok "ctl log $id | grep -q 'your wait $slow (\"e2e: slow\") ended: its check failed 3 runs in a row, the last with: it took longer than'" 420 ||
  fail "three failed runs didn't wake the session"
[[ $(open_waits) == 0 ]] || fail "the wait whose check failed is still open"

step "the owner signs in to OAuth-only servers: CIMD, dynamic registration, and a client given by hand"
oauth_state() { k exec deploy/mock-oauth -- curl -fsS localhost:8000/admin/state; }
client=$(curl -fsS "$SLOPPOD_URL/oauth/client")
[[ $(jq -r .client_id <<<"$client") == "$public/oauth/client" ]] || fail "the client ID metadata document: $client"
[[ $(jq -r '.redirect_uris[0]' <<<"$client") == "$public/oauth/callback" ]] || fail "the document's redirect URI: $client"
declare -A defs
for scenario in cimd dcr manual; do
  existing=$(get capabilities | jq -r --arg n "oauth-$scenario" '[.[] | select(.name == $n)][0].id // empty')
  [[ -n $existing ]] && curl -fsS -X DELETE "$api/capabilities/$existing" >/dev/null
  defs[$scenario]=$(post capabilities "$(jq -nc --arg n "oauth-$scenario" --arg u "$oauth/$scenario/mcp" \
    '{name: $n, description: "e2e: an OAuth-only server", mcp_url: $u}')" | jq -r .id)
done
# Discovery: the challenge's resource metadata (cimd), else the well-known URI with the server's path (dcr); the
# issuer's metadata, with its path inserted; the client in the spec's order; the scopes the server names, plus
# offline_access.
found=$(get "capabilities/${defs[cimd]}/oauth")
echo "$found"
jq -e --arg i "$oauth/cimd" --arg r "$oauth/cimd/mcp" \
  '.registration == "cimd" and .issuer == $i and .resource == $r and .scopes == ["files:read", "offline_access"]' \
  <<<"$found" >/dev/null || fail "discovery of the CIMD server"
get "capabilities/${defs[dcr]}/oauth" | jq -e '.registration == "dcr"' >/dev/null || fail "discovery of the DCR server"
found=$(get "capabilities/${defs[manual]}/oauth")
jq -e --arg cb "$public/oauth/callback" '.registration == "none" and (.why | contains($cb))' <<<"$found" >/dev/null ||
  fail "discovery of a server that needs a client by hand: $found"
# Signs in as the owner's browser would: to the authorization server (from inside the cluster, where its name
# resolves), which answers at once, then back to the runtime's callback, through the port-forward.
sign_in() {
  local start authorize back
  start=$(curl -sS -X POST -H 'content-type: application/json' -d "${2:-"{}"}" "$api/capabilities/$1/oauth")
  authorize=$(jq -r '.authorize_url // empty' <<<"$start")
  [[ -n $authorize ]] || { echo "$start"; return 1; }
  back=$(k exec deploy/mock-oauth -- curl -sS -o /dev/null -w '%{redirect_url}' --resolve mock-oauth:8000:127.0.0.1 "$authorize")
  [[ $back == "$public/oauth/callback?"* ]] || { echo "back to $back"; return 1; }
  curl -sS -o /dev/null -w '%{redirect_url}' "$SLOPPOD_URL/oauth/callback?${back#*\?}"
}
for scenario in cimd dcr; do
  result=$(sign_in "${defs[$scenario]}") || fail "signing in to the $scenario server: $result"
  [[ $result == *"oauth=${defs[$scenario]}&result=signed-in"* ]] || fail "the $scenario sign-in came back $result"
done
out=$(sign_in "${defs[manual]}" || true)
grep -q 'redirect URI' <<<"$out" || fail "a sign-in with no client that works started: $out"
wrong=$(sign_in "${defs[manual]}" '{"client": {"client_id": "by-hand", "issuer": "https://elsewhere.invalid"}}' || true)
grep -q 'registered with https://elsewhere.invalid' <<<"$wrong" || fail "a client given for another issuer started a sign-in: $wrong"
result=$(sign_in "${defs[manual]}" "$(jq -c '{client: {client_id: "by-hand", issuer: .issuer}}' <<<"$found")") || fail "signing in with a client by hand: $result"
[[ $result == *"result=signed-in"* ]] || fail "the sign-in with a client by hand came back $result"
seen=$(oauth_state)
jq -e --arg c "$public/oauth/client" --arg r "$oauth/cimd/mcp" \
  '[.authorize[] | select(.scenario == "cimd")][0] | .client_id == $c and .code_challenge_method == "S256" and .resource == $r' \
  <<<"$seen" >/dev/null || fail "the CIMD sign-in's authorization request: $(jq -c .authorize <<<"$seen")"
jq -e '[.registrations[] | select(.scenario == "cimd")] | length == 0' <<<"$seen" >/dev/null ||
  fail "registered with a server that takes CIMD"
jq -e '[.registrations[] | select(.scenario == "dcr")][0].application_type == "web"' <<<"$seen" >/dev/null ||
  fail "the DCR server wasn't registered with"
jq -e '[.authorize[] | select(.scenario == "dcr")][0].client_id == "dcr-1"' <<<"$seen" >/dev/null ||
  fail "the DCR sign-in didn't use its registered client"
jq -e '[.authorize[] | select(.scenario == "manual")][0].client_id == "by-hand"' <<<"$seen" >/dev/null ||
  fail "the sign-in with a client by hand didn't use it"
signed_in=$(get capabilities | jq -r --arg d "${defs[cimd]}" '.[] | select(.id == $d) | .credential_id')
get credentials | jq -e --arg c "$signed_in" '.[] | select(.id == $c) | .kind == "oauth" and .config.registration == "cimd"' \
  >/dev/null || fail "the CIMD definition doesn't use its sign-in"

step "a session reaches the signed-in server with a fresh token, never its own"
ctl wait "$id" --timeout 120
post "sessions/$id/grants" '{"capability": "oauth-cimd"}' >/dev/null
call_server='curl -sS -w " status=%{http_code}" -H "Authorization: Bearer the-agent-s-own" -H "content-type: application/json" -d "{\"jsonrpc\":\"2.0\",\"id\":7,\"method\":\"tools/call\",\"params\":{\"name\":\"whoami\",\"arguments\":{}}}" http://127.0.0.1:7811/servers/oauth-cimd'
out=$(timeout 300 "$ctlbin" prompt "$id" "$(script 'server: {result}' "$(bash_tool "$call_server")")" --allow)
echo "$out" | tail -3
grep -q 'token=cimd-' <<<"$out" || fail "the server wasn't reached with the sign-in's token"
last=$(oauth_state | jq -c '[.mcp[] | select(.scenario == "cimd")][-1]')
jq -e '(.authorization | startswith("Bearer access-cimd-")) and .cookie == null' <<<"$last" >/dev/null ||
  fail "the server got $last, not the sign-in's token alone"

step "an access token the server stops taking is refreshed, and a revoked refresh token signs the server out"
k exec deploy/mock-oauth -- curl -fsS -X POST localhost:8000/admin/expire >/dev/null
ctl wait "$id" --timeout 120
out=$(timeout 300 "$ctlbin" prompt "$id" "$(script 'server: {result}' "$(bash_tool "$call_server")")" --allow)
echo "$out" | tail -3
grep -q 'token=cimd-' <<<"$out" || fail "the request wasn't sent again with a refreshed token"
oauth_state | jq -e '[.tokens[] | select(.scenario == "cimd" and .grant_type == "refresh_token")] | length == 1' >/dev/null ||
  fail "the token wasn't refreshed once"
k exec deploy/mock-oauth -- curl -fsS -X POST localhost:8000/admin/revoke >/dev/null
ctl wait "$id" --timeout 120
out=$(timeout 300 "$ctlbin" prompt "$id" "$(script 'server: {result}' "$(bash_tool "$call_server")")" --allow)
echo "$out" | tail -3
grep -q "sign-in has lapsed" <<<"$out" || fail "a lapsed sign-in wasn't said so"
grep -q 'status=503' <<<"$out" || fail "a lapsed sign-in wasn't a 503"
get credentials | jq -e --arg c "$signed_in" '.[] | select(.id == $c) | .config.signed_out.reason | contains("invalid_grant")' \
  >/dev/null || fail "the credential isn't signed out"
get dashboard | jq -e --arg d "${defs[cimd]}" '[.sign_ins[] | select(.definition == $d)] | length == 1' >/dev/null ||
  fail "the dashboard doesn't list the lapsed sign-in"
for scenario in cimd dcr manual; do
  curl -fsS -X DELETE "$api/capabilities/${defs[$scenario]}" >/dev/null
done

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
curl -fsS -X DELETE "$api/sessions/$id2" >/dev/null
curl -fsS -X DELETE "$api/work/graphs/$graph" >/dev/null
# The credentials go before the run says it passed: an App left behind would make the next run take it for the user's
# own and skip the webhook and pull request steps, so a run that can't delete it fails; a token left behind keeps
# reaching `e2e/repo` once the runtime reads real GitHub again, which the run says but doesn't fail for. The trap takes
# both away on an early stop, and says so if it can't.
cleanup_app || fail "the e2e-app credential $app_created could not be deleted: it stays"
app_created=
cleanup_token || echo "the e2e-token credential $token_created could not be deleted: it stays" >&2
token_created=
echo PASS
