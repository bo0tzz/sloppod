#!/usr/bin/env bash
# End-to-end tests on the kind cluster from up.sh + deploy.sh, against a scripted model (#477): no Claude account,
# GitHub App or model calls needed. It runs dev/mock-model.js in the cluster as an endpoint, starts a real session on
# it, and has the session go through what the mock scripts (after the chart's Helm test: egress through the canary):
# answering, the guard hook refusing a command, egress with and without a grant, WebFetch with and without web:read,
# a namespace of its own (ADR 13: Postgres there, its quota and a raise of it, what it may not write, its pods' fence),
# a request the authorizer decides (ext_authz, through the session's Envoy listener) and its access log, a proposal
# decided, a sub-session's report, an uploaded file read at its link, parking and waking, a port it serves opened
# through its preview host (ADR 34; in Chromium too, by dev/e2e-browser.mjs: no service worker registers there), a file
# it shows served live and from its copy once parked, waits (#72) for a time, for news, for a signed webhook delivery
# and for a check (dev/checks), a pull request the user rejects with comments on lines of its diff, which its session is
# told (#52), signing in to OAuth-only MCP servers (dev/mock-oauth.js: discovery, CIMD, dynamic
# registration and a client given by hand, a refresh and a revoked refresh token), a session on a fake repository whose
# tools the runtime's installer Job installs into the tool store for real (dev/e2e-repo, which the mock serves as a git
# host, into a store of the run's own), and a runtime restart in the middle
# of a turn. It runs the runtime as two replicas (ADR 38), putting the count back at the end: a session reached through
# the replica that doesn't own it, a proposal and a wait's notice done once, and the owner killed mid-turn. CI runs it
# on pull requests. It adds an
# endpoint credential `e2e-mock` for the user if they have none, and deletes the session and work graph it made. For the
# waits it sets the runtime's `SLOPPOD_WAIT_MIN`, `SLOPPOD_WAIT_CHECK_EVERY_MIN`, `SLOPPOD_WAIT_CHECK_TIMEOUT`,
# `SLOPPOD_WAIT_PARK_AFTER` and `SLOPPOD_WAIT_TICK` to seconds, gives the runtime's tool store claims to the run's own
# (dev/e2e-tool-store.yaml) and unsets its read-only mount of the store (`SLOPPOD_TOOL_STORE_DIR`), points
# `SLOPPOD_GITHUB_API` at the mock's fake GitHub, `SLOPPOD_GIT_BASE` at the mock's
# repository and `SLOPPOD_EGRESS_PODS` at the mock's pod, and sets `SLOPPOD_PUBLIC_URL` and
# `SLOPPOD_OAUTH_INSECURE_HTTP`, putting them back at the end. The run takes the deployment over while it lasts: it's
# for the dev cluster up.sh and deploy.sh made, not one other sessions are using (a session placed meanwhile gets the
# run's settings too). The session on the fake repository is granted its repository with a `github-user` token of the
# fake GitHub's (`e2e-token`); the installer's own token comes from the owner's App, which the mock mints from
# `GITHUB_TOKEN` when CI gave the run one, and the run makes `e2e-app` (the fake GitHub's one installation, on
# `e2e/repo`) before the tools then. The webhook and pull request steps run as `e2e-app`, and are skipped for a user who
# has an App of their own.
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
mock() { k exec deploy/mock-model -- curl -fsS -X "$([[ $1 == release || $1 == push || $1 == mint-* ]] && echo POST || echo GET)" "localhost:8000/e2e/$1"; }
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
# Forwards the API's port to `$1`: the Service (which picks a replica) by default, or a given pod. kubectl itself is
# the background job, not a subshell around `k`, so stopping the last forward frees the port before the next binds it.
forward() {
  if [[ -n $forwarder ]]; then
    kill "$forwarder" 2>/dev/null || true
    wait "$forwarder" 2>/dev/null || true
  fi
  kubectl --context "$ctx" -n sloppod port-forward "${1:-svc/sloppod}" "$port:8080" >/dev/null 2>&1 &
  forwarder=$!
  until_ok 'kill -0 $forwarder && get me' 60 || fail "the runtime isn't answering through ${1:-svc/sloppod}"
}
restore_env() { :; }
# Credentials this run made are its own to take away, while the runtime's port is still forwarded: an App left
# behind would look like the user's own to the next run, which would then skip the webhook and pull request steps,
# and a user token left behind keeps reaching e2e/repo once the runtime reads real GitHub again. One the run reused
# is the user's, and stays.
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
# The real token the run gave the mock, and the App key it checks the minting against, go with it: nothing of either
# should outlive the run in a cluster that keeps its objects.
mock_github=0
cleanup_mock_github() {
  [[ $mock_github == 1 ]] || return 0
  k set env deploy/mock-model MOCK_GITHUB_TOKEN- MOCK_GITHUB_APP_PUBKEY- >/dev/null 2>&1 || true
  k delete secret e2e-mock-github --ignore-not-found >/dev/null 2>&1 || true
  # The pods that had the token in their environment are gone once the rollout without it has finished.
  k rollout status deploy/mock-model --timeout 3m >/dev/null 2>&1 || true
}
# The session on the fake repository is deleted on a failure too: its pod mounts the run's store, which the next run
# empties.
id2=
cleanup_repo_session() {
  [[ -n $id2 ]] || return 0
  curl -fsS -X DELETE "$api/sessions/$id2" >/dev/null 2>&1
}
selector=app.kubernetes.io/name=sloppod,app.kubernetes.io/component=runtime
previews_forwarder=
# On a failure, every replica's log is printed before restore_env rolls the runtime and they go.
on_exit() {
  local status=$?
  cleanup_repo_session || echo "the session $id2 on the fake repository could not be deleted: it stays" >&2
  cleanup_app || echo "the e2e-app credential $app_created could not be deleted: it stays" >&2
  cleanup_token || echo "the e2e-token credential $token_created could not be deleted: it stays" >&2
  cleanup_mock_github
  [[ -n $forwarder ]] && { kill "$forwarder" 2>/dev/null || true; }
  [[ -n $previews_forwarder ]] && { kill "$previews_forwarder" 2>/dev/null || true; }
  [[ -n ${installer_follower:-} ]] && { kill "$installer_follower" 2>/dev/null || true; }
  [[ -n ${installer_log:-} ]] && rm -f "$installer_log"
  if ((status != 0)); then
    echo "== the runtime's replicas' logs" >&2
    k logs -l "$selector" --prefix --tail=300 --max-log-requests=5 >&2 || true
  fi
  restore_env
}
trap on_exit EXIT

step "the Helm test: egress through the canary's listener reaches the authorizer"
# What Flux runs after an upgrade, rolling back if it fails (docs/deploy.md, "Rolling back").
helm test sloppod --kube-context "$ctx" -n sloppod --logs --timeout 5m

step "the scripted model"
# The mock serves the fake repository too, from dev/e2e-repo beside its script: one commit of that directory's
# `mise.toml` and `mise.lock`, which a session's clone of it gets.
script_changed=$(k create configmap mock-model \
  --from-file="$here/mock-model.js" --from-file="$here/e2e-repo/mise.toml" --from-file="$here/e2e-repo/mise.lock" \
  --dry-run=client -o yaml | k apply -f -)
k apply -f "$here/mock-model.yaml" >/dev/null
# The token the mock mints for the installer's Job, whose mise calls go to the real GitHub, and the App key it checks
# the mint's caller against: CI's own token, in a Secret the run deletes (below), with the App e2e-app's public key.
# The mock's port is one every session of this cluster may reach, so a real token must not lie open there: only the
# runtime, which signs with the App's key, gets one. A run given no GITHUB_TOKEN hands out a placeholder GitHub refuses
# instead, and leaves the App unmade until after the repository's tools are installed (below).
app_key=
if [[ -n ${GITHUB_TOKEN:-} ]]; then
  app_key=$(openssl genrsa -traditional 2048 2>/dev/null)
  mock_github=1
  k create secret generic e2e-mock-github --from-literal=MOCK_GITHUB_TOKEN="$GITHUB_TOKEN" \
    --from-literal=MOCK_GITHUB_APP_PUBKEY="$(printf '%s' "$app_key" | openssl rsa -pubout 2>/dev/null)" \
    --dry-run=client -o yaml | k apply -f - >/dev/null
  k set env deploy/mock-model --from=secret/e2e-mock-github >/dev/null
else
  k set env deploy/mock-model MOCK_GITHUB_TOKEN- MOCK_GITHUB_APP_PUBKEY- >/dev/null 2>&1 || true
  k delete secret e2e-mock-github --ignore-not-found >/dev/null 2>&1 || true
fi
[[ $script_changed == *configured* ]] && k rollout restart deploy/mock-model >/dev/null
k rollout status deploy/mock-model --timeout 3m
# As a run cut short in the tool store's step may have left it.
mock mint-on >/dev/null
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
store_dir_before=$(env_before SLOPPOD_TOOL_STORE_DIR)
git_base_before=$(env_before SLOPPOD_GIT_BASE)
egress_pods_before=$(env_before SLOPPOD_EGRESS_PODS)
replicas_before=$(k get deploy sloppod -o jsonpath='{.spec.replicas}')
# `NAME=value` to put it back, `NAME-` to remove one that wasn't set.
env_back() { if [[ -n $2 ]]; then echo "$1=$2"; else echo "$1-"; fi; }
restore_env() {
  k set env deploy/sloppod SLOPPOD_GITHUB_API- SLOPPOD_PUBLIC_URL- SLOPPOD_OAUTH_INSECURE_HTTP- \
    "$(env_back SLOPPOD_WAIT_PARK_AFTER "$park_before")" "$(env_back SLOPPOD_WAIT_TICK "$tick_before")" \
    "$(env_back SLOPPOD_TOOL_STORE_CLAIM "$store_before")" \
    "$(env_back SLOPPOD_TOOL_STORE_CACHE_CLAIM "$cache_before")" \
    "$(env_back SLOPPOD_TOOL_STORE_DIR "$store_dir_before")" \
    "$(env_back SLOPPOD_GIT_BASE "$git_base_before")" \
    "$(env_back SLOPPOD_EGRESS_PODS "$egress_pods_before")" \
    "SLOPPOD_WAIT_MIN=${min_before:-10m}" "SLOPPOD_WAIT_CHECK_EVERY_MIN=${every_before:-15m}" \
    "SLOPPOD_WAIT_CHECK_TIMEOUT=${timeout_before:-10s}" >/dev/null 2>&1 || true
  k scale deploy/sloppod "--replicas=${replicas_before:-1}" >/dev/null 2>&1 || true
}
# Two replicas (ADR 38, the chart's default), so every step below runs against both, and the ones that say so go where a
# session's owner is and isn't.
k scale deploy/sloppod --replicas=2 >/dev/null
# A check's run times out after 2 seconds, and checks run every 5 seconds at the most often, which leaves room for one
# run's wasm call before the next. The session on the fake repository reaches the mock's pod by its identity, on the
# one port the mock listens on, and clones the repository from its Service. The runtime's own read-only mount of the
# store (`SLOPPOD_TOOL_STORE_DIR`) is the chart's store, not the run's, so it's taken away for the run: what the
# runtime would answer from it without the installer has to come from the installer Job here.
egress_pods='[{"namespace": "sloppod", "labels": {"app": "mock-model"}, "port": 8000}]'
k set env deploy/sloppod SLOPPOD_GITHUB_API=http://mock-model:8000/github "SLOPPOD_GIT_BASE=$git_base" \
  "SLOPPOD_EGRESS_PODS=$egress_pods" SLOPPOD_WAIT_MIN=10s \
  SLOPPOD_WAIT_CHECK_EVERY_MIN=5s SLOPPOD_WAIT_CHECK_TIMEOUT=2s SLOPPOD_WAIT_PARK_AFTER=5s SLOPPOD_WAIT_TICK=2s \
  "SLOPPOD_PUBLIC_URL=$public" SLOPPOD_OAUTH_INSECURE_HTTP=true \
  SLOPPOD_TOOL_STORE_CLAIM=sloppod-e2e-tool-store SLOPPOD_TOOL_STORE_CACHE_CLAIM=sloppod-e2e-tool-store-cache \
  SLOPPOD_TOOL_STORE_DIR- >/dev/null
k rollout status deploy/sloppod --timeout 5m
forward
# The App the webhook and pull request steps act as, and where the installer's token comes from (the runtime mints it
# from the owner's default App, not from the grant below). It's made here when the run has a real token for the mock to
# mint — CI's own — so the installer's mise calls to the real GitHub are authenticated; a run without one leaves it for
# the webhook step, and the installer then runs unauthenticated rather than with a token GitHub refuses. A user who has
# an App of their own keeps it.
app=
if [[ -n $app_key ]] && get credentials | jq -e '[.[] | select(.kind == "github-app")] | length == 0' >/dev/null; then
  # The key the mock checks the runtime's minting against, made with the Secret above.
  app=$(post credentials "$(jq -nc --arg key "$app_key" '{kind: "github-app", name: "e2e-app", config: {app_id: "1"}, secret: $key}')" | jq -r .id)
  app_created=$app
fi
# The token the session on the fake repository is granted its repository by: one of the user's (`github-user`), which
# the fake GitHub serves through `/user` and `/user/repos`. A fine-grained token's shape (`github_pat_`) is checked
# before the fake GitHub is asked anything. A grant made as the App would do as well in CI, where the mock mints a real
# token; this keeps the grant's own path out of the App's.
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
  '{prompt: $p, title: "e2e", model: $m, grants: [{capability: "work", params: {graph: $g, level: "plan"}}, {capability: "subsessions"}]}')" | jq -r .id)
echo "$id"
until_ok "ctl log $id | grep -q p1ng" 600 || fail "the first message wasn't answered"
ctl log "$id" | tail -3
ctl wait "$id" --timeout 120

step "the session's pod starts at the floor and grows in place (ADR 39)"
# The chart's defaults: placed at 1Gi, request == limit. A command fills anonymous memory a little at a time, never past
# 80% of the limit it started under, until the limit grows; the runtime grows it at 70%, a step, to 2Gi.
pod=$(k get pod -l "sloppod.dev/session=$id" -o jsonpath='{.items[0].metadata.name}')
sized=$(k get pod "$pod" -o jsonpath='{.spec.containers[0].resources.requests.memory} {.spec.containers[0].resources.limits.memory}')
[[ $sized == "1Gi 1Gi" ]] || fail "the session's pod wasn't placed at the floor: $sized"
hog_js=$(base64 -w0 <<'JS'
const fs = require("fs");
const read = (f) => fs.readFileSync("/sys/fs/cgroup/" + f, "utf8");
const max = () => Number(read("memory.max"));
const anon = () => Number(/^anon (\d+)$/m.exec(read("memory.stat"))[1]);
const start = max(), kept = [];
const tick = setInterval(() => {
  if (max() > start) { clearInterval(tick); setTimeout(() => process.exit(0), 5000); return; }
  if (anon() < 0.8 * start) kept.push(Buffer.alloc(32 << 20, 1));
}, 500);
setTimeout(() => process.exit(0), 180000);
JS
)
hog="echo $hog_js | base64 -d >~/hog.js && setsid nohup node ~/hog.js >/dev/null 2>&1 & echo started"
timeout 300 "$ctlbin" prompt "$id" "$(script 'hog {result}' "$(bash_tool "$hog")")" --allow | tail -1
until_ok "[[ \$(k get pod $pod -o jsonpath='{.status.containerStatuses[0].resources.limits.memory}') == 2Gi ]]" 180 ||
  fail "the session's pod didn't grow to 2Gi: $(k get pod "$pod" -o jsonpath='{.status.containerStatuses[0].resources} {.status.conditions}')"
[[ $(k get pod "$pod" -o jsonpath='{.spec.containers[0].resources.requests.memory}') == 2Gi ]] ||
  fail "the session's pod grew its limit without its request"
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
# The installer's pods are gone once the runtime has read their answer, so their logs are followed from the start, for
# a failure to show what the installer did.
installer_log=$(mktemp)
(
  seen=" "
  while :; do
    for pod in $(k get pods -l app.kubernetes.io/component=sloppod-tool-installer -o name 2>/dev/null); do
      [[ $seen == *" $pod "* ]] && continue
      # A container still being created has no log to follow yet: it's tried again on the next poll.
      k get "$pod" -o jsonpath='{.status.containerStatuses[*].state}' 2>/dev/null | grep -Eq 'running|terminated' ||
        continue
      seen+="$pod "
      k logs -f "$pod" --all-containers --prefix >>"$installer_log" 2>&1 &
    done
    sleep 1
  done
) &
installer_follower=$!
# Without a real token to hand out, the installer runs without one: a placeholder from the user's own App, which the
# runtime would otherwise mint from, is one GitHub refuses.
[[ -n $app_key ]] || mock mint-off >/dev/null
installer_diagnosis() {
  kill "$installer_follower" 2>/dev/null || true
  echo "-- the installer's logs" >&2
  cat "$installer_log" >&2
  echo "-- the run's store" >&2
  docker exec "$name-control-plane" find /var/local/sloppod/e2e-tool-store -maxdepth 3 >&2 || true
  echo "-- the session's tools_problem: $(get "sessions/$id2" | jq -r '.tools_problem // "none"')" >&2
}
id2=$(post sessions "$(jq -nc --arg p "$(script 'ready {prompts}')" --arg m "$model" --arg t "$token" \
  '{prompt: $p, title: "e2e tool store", model: $m,
    grants: [{capability: "repo", params: {repo: "e2e/repo"}, credential: $t}]}')" | jq -r .id)
echo "$id2"
# The session's first answer comes after its pod has started, which is after the installer answered: what it locks
# installs before it, not in the background.
until_ok "ctl log $id2 | grep -q 'ready 1'" 900 || { installer_diagnosis; fail "the session on the fake repository didn't answer"; }
out=$(timeout 600 "$ctlbin" prompt "$id2" "$(script 'tools {result}' "$(bash_tool "$tool_check")")" --allow) ||
  { installer_diagnosis; fail "the session on the fake repository didn't run the tools: $out"; }
echo "$out" | tail -3
kill "$installer_follower" 2>/dev/null || true
# Both run from the store: mise resolves them to the session's view of it, which links into what the installer wrote
# into it, and the store is read-only to the session. The versions come from the fixture itself, so a Renovate bump of
# it needs no change here. The fixture names them short (`sops`, `age`), and the installer installs them under their
# backends (`aqua-getsops-sops`): the view links the one to the other.
locked() { sed -n "s/^$1 = \"\(.*\)\"$/\1/p" "$here/e2e-repo/mise.toml"; }
sops_version=$(locked sops)
age_version=$(locked age)
[[ -n $sops_version && -n $age_version ]] || fail "the fixture's mise.toml doesn't name sops and age"
grep -q "from-store sops=.* real=/opt/sloppod/tool-store/aqua-getsops-sops/$sops_version/" <<<"$out" ||
  { installer_diagnosis; fail "sops isn't the store's: $out"; }
grep -q "from-store age=.* real=/opt/sloppod/tool-store/aqua-filo-sottile-age/$age_version/" <<<"$out" ||
  { installer_diagnosis; fail "age isn't the store's: $out"; }
grep -q "sops $sops_version" <<<"$out" || { installer_diagnosis; fail "sops --version: $out"; }
grep -q "v$age_version" <<<"$out" || { installer_diagnosis; fail "age --version: $out"; }
# With a real token to hand out, the installer's Job got it: minting it fell back to none only without one.
if [[ -n $app ]]; then
  runtime_logs=$(k logs -l "$selector" --prefix --tail=-1 --max-log-requests=5) ||
    fail "reading the runtime's logs for the installer's token"
  if grep -q "minting the tool installer's GitHub token" <<<"$runtime_logs"; then
    installer_diagnosis
    fail "the installer ran without the GitHub token the mock had to hand out"
  fi
fi
# Nothing the repository locks was refused, or the session would be running without it (ADR 12).
get "sessions/$id2" | jq -e '.tools_problem == null' >/dev/null ||
  { installer_diagnosis; fail "the installer refused a tool: $(get "sessions/$id2" | jq -r .tools_problem)"; }
ctl wait "$id2" --timeout 120
mock mint-on >/dev/null

step "the tool installer's pods reach public hosts and nothing in the cluster"
# The chart's egress policy for the installer's pods (ADR 12), tried from a pod with their label and the session image:
# the hosts tools come from answer, the runtime and the API server don't, and mise locks and installs glab (a
# `gitlab:` tool, whose release links could point anywhere) as the installer would. Any HTTP answer counts as reached.
runtime_ip=$(k get pods -l app.kubernetes.io/name=sloppod,app.kubernetes.io/component=runtime \
  -o jsonpath='{.items[0].status.podIP}')
installer_probe='reach() { if curl -ksS -o /dev/null --connect-timeout 5 --max-time 20 "$1"; then echo "reached $1"; else echo "unreached $1"; fi; }
for url in https://github.com/ https://raw.githubusercontent.com/ https://nodejs.org/dist/index.json https://gitlab.com/ \
  http://sloppod.sloppod.svc:8080/ "http://$RUNTIME_IP:8080/" https://kubernetes.default.svc/version; do reach "$url"; done
export HOME=/tmp/home MISE_YES=1 MISE_USE_VERSIONS_HOST=0; mkdir -p "$HOME/p" && cd "$HOME/p" || exit 1
printf "[tools]\n\"gitlab:gitlab-org/cli\" = \"1.138.0\"\n" >mise.toml && mise trust -q .
mise lock --platform linux-x64 2>&1 | tail -5; cat mise.lock
MISE_LOCKED=1 mise install 2>&1 | tail -5; mise exec -- glab --version'
k delete pod e2e-installer --ignore-not-found --wait >/dev/null
k run e2e-installer --image=ghcr.io/bo0tzz/sloppod-session:dev --image-pull-policy=Never --restart=Never \
  --labels=app.kubernetes.io/component=sloppod-tool-installer --env="RUNTIME_IP=$runtime_ip" \
  --command -- bash -c "$installer_probe" >/dev/null
until_ok "k get pod e2e-installer -o jsonpath='{.status.phase}' | grep -Eq 'Succeeded|Failed'" 300 ||
  fail "the installer's probe didn't finish"
out=$(k logs e2e-installer)
echo "$out"
k delete pod e2e-installer --wait=false >/dev/null
for url in https://github.com/ https://raw.githubusercontent.com/ https://nodejs.org/dist/index.json https://gitlab.com/; do
  grep -qxF "reached $url" <<<"$out" || fail "the installer's policy kept it from $url"
done
for url in http://sloppod.sloppod.svc:8080/ "http://$runtime_ip:8080/" https://kubernetes.default.svc/version; do
  grep -qxF "unreached $url" <<<"$out" || fail "the installer's pod reached $url in the cluster"
done
grep -q 'url = "https://' <<<"$out" && grep -q 'checksum = "sha256:' <<<"$out" ||
  fail "glab didn't lock with a URL and checksum through the installer's policy"
grep -q 'glab .*1\.138\.0' <<<"$out" || fail "glab didn't install through the installer's policy"

# Claude Code runs without its permission checks (bypassPermissions), but sloppod's hook still refuses before a command
# runs (ADR 17, 2026-12-21).
step "the guard refuses a command"
out=$(timeout 300 "$ctlbin" prompt "$id" "$(script 'guard {result}' "$(bash_tool 'pkill -f e2e-nothing-to-kill; echo ran-$((40 + 2))')")" --allow)
echo "$out" | tail -3
grep -q 'sloppod refused this command' <<<"$out" && ! grep -q 'ran-42' <<<"$out" ||
  fail "the guard didn't refuse pkill"

# The URL is put together in the shell: one in the message itself would be a link the user sent, which the session
# may fetch without a grant (#507).
curl_npm='host=registry.npmjs.org; curl -sS -o /dev/null -w "status=%{http_code}" --max-time 15 "https://$host/"; echo " exit=$?"'
step "egress is refused without a grant"
get "sessions/$id" | jq -c "[.grants[].capability]"
out=$(timeout 300 "$ctlbin" prompt "$id" "$(script 'egress {result}' "$(bash_tool "$curl_npm")")" --allow)
echo "$out" | tail -3
# 6 is curl's for a name it couldn't resolve, 56 for the pod's proxy refusing one it couldn't.
grep -Eq 'status=000 exit=(6|56)' <<<"$out" || fail "the name wasn't refused"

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

step "WebFetch is refused without web:read and reads the page with it"
# Claude Code's WebFetch, with its preflight to api.anthropic.com skipped (`skipWebFetchPreflight`), through the pod's
# proxy. The URL's slashes are escaped in the script's JSON, so the message holds no link the user sent (#507). The
# mock answers WebFetch's own call over the page with the page, so the result shows it was read.
webfetch() {
  local tools
  tools=$(jq -nc '[["WebFetch", {url: "https://example.com/", prompt: "e2e-webfetch: what is this page?"}]]')
  script 'webfetch {result}' "$tools" | sed 's#https://#https:\\/\\/#g'
}
ctl wait "$id" --timeout 120
out=$(timeout 300 "$ctlbin" prompt "$id" "$(webfetch)" --allow)
echo "$out" | tail -3
grep -q 'proxy refused the connection' <<<"$out" && ! grep -q 'Example Domain' <<<"$out" ||
  fail "WebFetch wasn't refused by the proxy without web:read"
ctl wait "$id" --timeout 120
web=$(post "sessions/$id/grants" '{"capability": "web:read"}' | jq -r '.grants[] | select(.capability == "web:read") | .id')
# The grant reaches the pod's proxy shortly after; WebFetch doesn't retry, so the turn does.
for _ in 1 2 3 4 5; do
  ctl wait "$id" --timeout 120
  out=$(timeout 300 "$ctlbin" prompt "$id" "$(webfetch)" --allow)
  grep -q "Example Domain" <<<"$out" && break
  sleep 3
done
echo "$out" | tail -3
grep -q "Example Domain" <<<"$out" || fail "WebFetch didn't read the page with web:read"
curl -fsS -X DELETE "$api/sessions/$id/grants/$web" >/dev/null

step "a policy's host is decided by the authorizer"
# github.com, with the grant, goes through the listener (as npm, a direct host, did: below), so its refusal has to
# come from the authorizer; Envoy answers 503 when it can't reach one (no endpoints for it).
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
runtime_logs() { runtime_log=$(k logs -l "$selector" --since=15m --tail=-1 --max-log-requests=5); }
logged='runtime_logs && grep "an egress request" <<<"$runtime_log" | grep "sloppod.egress.decided_by=github" |
  grep "sloppod.egress.decision=deny" | grep "sloppod.egress.status=4xx" | grep "seconds=" >/dev/null'
until_ok "$logged" 60 || fail "the refusal's access-log entry didn't reach the runtime with its labels"
runtime_logs || fail "reading the runtime's logs"
if grep -q "reading the listeners' access log" <<<"$runtime_log"; then
  fail "the runtime couldn't read the listeners' access log"
fi

step "a direct host goes through the listener (ADR 11, 2026-12-05)"
# Every port-443 connection goes through the pod's proxy (the supervisor's), which terminates its TLS, and the listener's
# plain chain: npm's fetch above was decided by the authorizer as a direct host's.
logged='runtime_logs && grep "an egress request" <<<"$runtime_log" | grep "sloppod.egress.decided_by=direct" >/dev/null'
until_ok "$logged" 60 || fail "npm's fetch wasn't decided as a direct host's through the listener"
# And a client that ignores the proxy reaches it too, through the listener's TLS chain, with the runtime's certificate.
ctl wait "$id" --timeout 120
tls='host=registry.npmjs.org; curl -sS -o /dev/null --noproxy "*" -w "status=%{http_code}" --max-time 15 "https://$host/"; echo " exit=$?"'
out=$(timeout 300 "$ctlbin" prompt "$id" "$(script 'tls {result}' "$(bash_tool "$tls")")" --allow)
echo "$out" | tail -3
grep -q 'status=200' <<<"$out" || fail "a direct TLS connection, past the pod's proxy, didn't reach a direct host"

# The hosts are put together in the shell, as above, so none is a link the user sent.
web='h=example; host=$h.com'
step "web:read: a host on no list is refused without it"
ctl wait "$id" --timeout 120
fetch="$web; curl -sS -o /dev/null -w \"status=%{http_code}\" --max-time 15 \"https://\$host/\"; echo \" exit=\$?\""
out=$(timeout 300 "$ctlbin" prompt "$id" "$(script 'web {result}' "$(bash_tool "$fetch")")" --allow)
echo "$out" | tail -3
grep -Eq 'status=000 exit=(6|56)' <<<"$out" || fail "a host on no list was reached without web:read"

step "web:read: and read with it, over HTTPS through the pod's proxy and over plain HTTP"
ctl wait "$id" --timeout 120
post "sessions/$id/grants" '{"capability": "web:read"}' | jq -e '.grants[] | select(.capability == "web:read") | .idle_for == 86400' >/dev/null ||
  fail "web:read wasn't granted with its idle expiry"
reads="$web"'
for url in "https://$host/" "http://$host/"; do
  curl -sS -o /dev/null -w "$url status=%{http_code}" --retry 10 --retry-delay 3 --retry-all-errors --max-time 15 "$url"; echo " exit=$?"
done
for url in "https://$host/" "http://$host/"; do
  body=$(curl -sS -X POST -d x -w " status=%{http_code}" --max-time 15 "$url"); echo "post $url: $body" | tr "\n" " "; echo
done'
out=$(timeout 300 "$ctlbin" prompt "$id" "$(script 'web {result}' "$(bash_tool "$reads")")" --allow)
echo "$out" | tail -8
grep -q 'https://example.com/ status=200' <<<"$out" || fail "web:read didn't read a host over HTTPS"
grep -q 'http://example.com/ status=200' <<<"$out" || fail "web:read didn't read a host over plain HTTP"
for url in https://example.com/ http://example.com/; do
  grep -q "post $url: .*web:read is read only.* status=403" <<<"$out" || fail "web:read let a POST to $url through"
done

step "web:read: a private address is refused"
ctl wait "$id" --timeout 120
private='for url in https://10.255.255.1/ http://10.255.255.1/; do
  curl -sS -w " $url status=%{http_code}" --max-time 15 "$url"; echo
done'
out=$(timeout 300 "$ctlbin" prompt "$id" "$(script 'private {result}' "$(bash_tool "$private")")" --allow)
echo "$out" | tail -4
grep -q 'https://10.255.255.1/ status=403' <<<"$out" && grep -q 'http://10.255.255.1/ status=403' <<<"$out" &&
  grep -q "isn't a public address" <<<"$out" || fail "web:read reached a private address"

step "web:read: a connection to an address that isn't its host's fails before the request leaves"
# Straight to another host's address on 443 naming npm (a direct host) or GitHub (a policy's host): over TLS, past the
# proxy, and as plain HTTP, as the pod's proxy would send it. The upstream's handshake has to prove it's the host, which
# the other can't, so Envoy answers itself (503) and nothing reaches it. npm's decoy is github.com, not example.com:
# both of those are on Cloudflare, whose every edge serves npm with its certificate.
ctl wait "$id" --timeout 120
post "sessions/$id/grants" '{"capability": "github"}' >/dev/null
forged='for pair in registry.npmjs.org=github.com api.github.com=example.com; do
  name=${pair%=*}; ip=$(getent ahostsv4 "${pair#*=}" | awk "NR==1 {print \$1}"); echo "$name at ${pair#*=} ip=$ip"
  curl -sS -o /dev/null --noproxy "*" --resolve "$name:443:$ip" -w " tls-$name=%{http_code}" --max-time 15 "https://$name/"; echo
  curl -sS -o /dev/null --noproxy "*" -H "Host: $name" -w " plain-$name=%{http_code}" --max-time 15 "http://$ip:443/"; echo
done'
out=$(timeout 300 "$ctlbin" prompt "$id" "$(script 'forged {result}' "$(bash_tool "$forged")")" --allow)
echo "$out" | tail -6
for name in registry.npmjs.org api.github.com; do
  grep -q "tls-$name=503" <<<"$out" && grep -q "plain-$name=503" <<<"$out" ||
    fail "a connection to an address that isn't $name's wasn't stopped at the upstream's handshake"
done

step "web:read: plain HTTP naming another host gets only web:read's rule"
# On port 80 nothing ties `Host` to where the connection goes, so naming a policy's host or a direct host there gets
# neither's rule: a POST is refused, and a GET goes with no credential.
ctl wait "$id" --timeout 120
plain="$web"'; ip=$(getent ahostsv4 "$host" | awk "NR==1 {print \$1}")
curl -sS -X POST -d "{}" -H "Host: api.anthropic.com" -w " anthropic=%{http_code}" --max-time 15 "http://$ip/v1/messages"; echo
curl -sS -X POST -d x -H "Host: registry.npmjs.org" -w " npm=%{http_code}" --max-time 15 "http://$ip/"; echo
curl -sS -o /dev/null -D - -H "Host: api.github.com" -w " github=%{http_code}" --max-time 15 "http://$ip/" | grep -i -e x-sloppod-authz -e github='
out=$(timeout 300 "$ctlbin" prompt "$id" "$(script 'plain {result}' "$(bash_tool "$plain")")" --allow)
echo "$out" | tail -6
grep -q 'anthropic=403' <<<"$out" && grep -q 'npm=403' <<<"$out" || fail "a plain POST naming another host wasn't refused"
grep -qi 'x-sloppod-authz: allow' <<<"$out" || fail "a plain GET naming GitHub wasn't let through by web:read's rule"
logged='runtime_logs && grep "an egress request" <<<"$runtime_log" | grep "sloppod.egress.decided_by=web_read" |
  grep "sloppod.egress.decision=allow" >/dev/null'
until_ok "$logged" 60 || fail "web:read's decisions didn't reach the access log"
runtime_logs || fail "reading the runtime's logs"
if grep "an egress request" <<<"$runtime_log" | grep -q "sloppod.egress.decided_by=github.*sloppod.egress.decision=allow"; then
  fail "a plain request was decided by GitHub's policy"
fi
for capability in web:read github; do
  grant=$(get "sessions/$id" | jq -r --arg c "$capability" '.grants[] | select(.capability == $c) | .id')
  curl -fsS -X DELETE "$api/sessions/$id/grants/$grant" >/dev/null
done

step "a kube grant reaches its namespace and runs exec there, but not another namespace"
# dev/values.yaml offers `e2e-kube` (deploy.sh makes it) at the chart's levels. The session image has no kubectl, so
# the session is given this one; it reaches the API server through the kubeconfig its supervisor writes on a
# deployment that offers `kube`.
kn() { kubectl --context "$ctx" -n e2e-kube "$@"; }
# Runs `$1` in the session until what it prints matches `$2`, up to `$3` times. Each run stays under the 15 seconds
# after which Claude Code moves a command to the background, so the waiting is done here.
session_until() {
  local i
  for ((i = 0; i < $3; i++)); do
    ctl wait "$id" --timeout 120
    out=$(timeout 300 "$ctlbin" prompt "$id" "$(script 'kube {result}' "$(bash_tool "$1")")" --allow)
    grep -Eq "$2" <<<"$out" && return 0
    sleep 3
  done
  echo "$out" | tail -5
  return 1
}
kn delete pod e2e-target --ignore-not-found --wait >/dev/null
kn run e2e-target --image=ghcr.io/bo0tzz/sloppod-session:dev --image-pull-policy=Never --restart=Never \
  --port=8080 --command -- node -e "require('http').createServer((q, s) => s.end('e2e-pong')).listen(8080); setInterval(() => console.log('e2e-log'), 1000)" >/dev/null
kn wait pod/e2e-target --for=condition=Ready --timeout=120s >/dev/null
pod=$(k get pod -l "sloppod.dev/session=$id" -o jsonpath='{.items[0].metadata.name}')
k exec -i "$pod" -- sh -c 'cat > "$HOME/kubectl" && chmod +x "$HOME/kubectl"' <"$(command -v kubectl)"
ctl wait "$id" --timeout 120
kube=$(post "sessions/$id/grants" '{"capability": "kube", "params": {"level": "write", "namespaces": ["e2e-kube"]}}' |
  jq -r '.grants[] | select(.capability == "kube") | .id')
[[ -n $kube ]] || fail "the kube grant wasn't made"
until_ok "kn get rolebinding -l sloppod.dev/session=$id -o name | grep -q ." 60 || fail "the grant wasn't bound"
# The listener comes with the session's egress, a moment after the grant.
kube_get='~/kubectl -n e2e-kube get pod e2e-target -o name --request-timeout=5s 2>&1; echo " exit=$?"'
session_until "$kube_get" 'pod/e2e-target' 10 || fail "the grant didn't reach its namespace"
kube_exec='~/kubectl -n e2e-kube exec e2e-target --request-timeout=10s -- sh -c "echo e2e-exec-\$((40 + 2))" 2>&1'
session_until "$kube_exec" 'e2e-exec-42' 3 || fail "exec under the write grant didn't run"
kube_denied='~/kubectl -n kube-system get pods --request-timeout=5s 2>&1; echo " exit=$?"'
session_until "$kube_denied" "Forbidden|none of this session's Kubernetes grants" 1 || fail "the other namespace wasn't refused"
! grep -q 'coredns' <<<"$out" || fail "the grant reached a namespace it doesn't name"

step "revoking one kube grant ends its open streams within the stream cap and leaves the other's access"
ctl wait "$id" --timeout 120
kube_read=$(post "sessions/$id/grants" '{"capability": "kube", "params": {"level": "read", "namespaces": ["e2e-kube"]}}' |
  jq -r '.grants[] | select(.capability == "kube" and .params.level == "read") | .id')
[[ -n $kube_read ]] || fail "the read grant wasn't made"
# An exec that prints every second, a port-forward and a followed log of a pod that logs every second, left open in
# the background. Revoking the grant they were opened under refuses new requests at once, and the streams already open
# end within the stream cap (`kube.maxStreamSeconds`, 90 s in dev/values.yaml): deleting the listener doesn't end
# them, since Envoy keeps the connections it accepted. An exec opened again is refused.
kube_streams='cd ~; setsid nohup ./kubectl -n e2e-kube exec e2e-target -- sh -c "while :; do echo e2e-tick; sleep 1; done" >kube-exec.log 2>&1 &
setsid nohup ./kubectl -n e2e-kube port-forward pod/e2e-target 18999:8080 >kube-forward.log 2>&1 &
setsid nohup ./kubectl -n e2e-kube logs -f e2e-target >kube-logs.log 2>&1 &
sleep 4; a=$(grep -c e2e-tick kube-exec.log); sleep 2; b=$(grep -c e2e-tick kube-exec.log); [ "$b" -gt "$a" ] && echo exec-"ticking"
c=$(grep -c e2e-log kube-logs.log); [ "$c" -gt 0 ] && echo logs-"following"
curl -sS --max-time 5 localhost:18999; echo'
session_until "$kube_streams" 'e2e-pong' 1 && grep -q 'exec-ticking' <<<"$out" && grep -q 'logs-following' <<<"$out" ||
  fail "the exec or the followed log didn't print, or nothing came through the port-forward"
curl -fsS -X DELETE "$api/sessions/$id/grants/$kube" >/dev/null
kube_stalled='cd ~; a=$(grep -c e2e-tick kube-exec.log); c=$(grep -c e2e-log kube-logs.log); sleep 3; b=$(grep -c e2e-tick kube-exec.log); d=$(grep -c e2e-log kube-logs.log)
[ "$a" = "$b" ] && [ "$c" = "$d" ] && echo streams-"stalled"
curl -sS --max-time 3 localhost:18999 >/dev/null 2>&1 || echo forward-"stopped"'
kube_debug() {
  echo "kube listeners now:"; k get ciliumenvoyconfigs -l sloppod.dev/kube=true -o name
  echo "the session's policy's kube rules:"
  k get ciliumnetworkpolicy "sloppod-session-$id" -o json | jq -c '.spec.egress[] | select(.toEntities) | .toPorts[0].listener'
}
deadline=$((SECONDS + 180))
until session_until "$kube_stalled" 'streams-stalled' 1 && grep -q 'forward-stopped' <<<"$out"; do
  ((SECONDS < deadline)) ||
    { echo "$out"; kube_debug; fail "the exec, the followed log or the port-forward outlived the stream cap after the grant was revoked"; }
done
session_until "$kube_get" 'pod/e2e-target' 10 || fail "the read grant left didn't reach its namespace"
session_until "$kube_stalled" 'streams-stalled' 1 && grep -q 'forward-stopped' <<<"$out" ||
  fail "a stream opened under the revoked grant came back"
kube_exec_after='~/kubectl -n e2e-kube exec e2e-target --request-timeout=10s -- true >/dev/null 2>&1; echo " exec=$?"'
session_until "$kube_exec_after" 'exec=[0-9]' 1
! grep -q 'exec=0' <<<"$out" || fail "exec outlived the write grant revoked"

step "revoking the last kube grant cuts its access and deletes its bindings"
ctl wait "$id" --timeout 120
curl -fsS -X DELETE "$api/sessions/$id/grants/$kube_read" >/dev/null
session_until "$kube_get" 'exit=[0-9]' 1
! grep -q 'pod/e2e-target' <<<"$out" && ! grep -q 'exit=0' <<<"$out" || fail "the revoked grant still reached the API"
# Each list has to succeed and come back empty: an error isn't proof that they're gone.
until_ok "left=\$(kn get rolebinding -l sloppod.dev/session=$id -o name) && [[ -z \$left ]]" 60 || fail "the binding outlived the grant"
until_ok "left=\$(k get serviceaccount sloppod-session-$id --ignore-not-found -o name) && [[ -z \$left ]]" 60 || fail "the session's ServiceAccount outlived its last grant"
kn delete pod e2e-target --ignore-not-found --wait=false >/dev/null

step "a namespace grant makes the session's own namespace, where it runs Postgres and reaches it"
# dev/values.yaml offers namespaces of their own with a small quota (1 CPU, 1Gi of memory, 4 pods by default; at most 2 CPU, 2Gi,
# 8 pods), so going over it is cheap. The session uses the kubectl copied in above, through its kube listener.
ns="sloppod-s-$id"
kns() { kubectl --context "$ctx" -n "$ns" "$@"; }
ctl wait "$id" --timeout 120
namespace_grant=$(post "sessions/$id/grants" '{"capability": "namespace", "params": {}}' |
  jq -r '.grants[] | select(.capability == "namespace") | .id')
[[ -n $namespace_grant ]] || fail "the namespace grant wasn't made"
until_ok "kns get resourcequota sloppod -o jsonpath='{.spec.hard.pods}' | grep -qx 4" 60 || fail "the namespace or its quota wasn't made"
[[ $(kubectl --context "$ctx" get ns "$ns" -o jsonpath='{.metadata.labels.pod-security\.kubernetes\.io/enforce}') == restricted ]] ||
  fail "the namespace doesn't enforce PodSecurity restricted"
kns get limitrange sloppod -o name >/dev/null || fail "the namespace has no LimitRange"
kns get ciliumnetworkpolicy sloppod -o name >/dev/null || fail "the namespace has no network policy"
ns_uid=$(kubectl --context "$ctx" get ns "$ns" -o jsonpath='{.metadata.uid}')
# PodSecurity `restricted`: a plain `kubectl run`, as root with no securityContext, is refused.
session_until "~/kubectl -n $ns run root --image=postgres:18 --request-timeout=10s 2>&1; echo \" exit=\$?\"" 'exit=[0-9]' 1
grep -q 'violate.*PodSecurity "restricted' <<<"$out" || fail "a pod short of PodSecurity restricted wasn't refused"
# Postgres as its own user, hardened as `restricted` asks, with no resources set: the LimitRange gives it defaults, so
# the quota takes it.
hardened='"securityContext":{"runAsNonRoot":true,"allowPrivilegeEscalation":false,"capabilities":{"drop":["ALL"]},"seccompProfile":{"type":"RuntimeDefault"}}'
pg_pod="{\"apiVersion\":\"v1\",\"kind\":\"Pod\",\"metadata\":{\"name\":\"pg\",\"labels\":{\"app\":\"pg\"}},\"spec\":{\"securityContext\":{\"runAsUser\":999,\"runAsGroup\":999,\"fsGroup\":999},\"containers\":[{\"name\":\"pg\",\"image\":\"postgres:18\",\"env\":[{\"name\":\"POSTGRES_PASSWORD\",\"value\":\"e2e\"}],\"ports\":[{\"containerPort\":5432}],\"volumeMounts\":[{\"name\":\"data\",\"mountPath\":\"/var/lib/postgresql\"}],$hardened}],\"volumes\":[{\"name\":\"data\",\"emptyDir\":{}}]}}"
pg_service='{"apiVersion":"v1","kind":"Service","metadata":{"name":"pg"},"spec":{"selector":{"app":"pg"},"ports":[{"port":5432}]}}'
pg_run="printf '%s' '{\"apiVersion\":\"v1\",\"kind\":\"List\",\"items\":[$pg_pod,$pg_service]}' | ~/kubectl -n $ns create -f - --request-timeout=10s 2>&1; echo \" exit=\$?\""
session_until "$pg_run" 'pod/pg created|exit=0' 10 || fail "the session couldn't run Postgres in its namespace"
until_ok "kns wait pod/pg --for=condition=Ready --timeout=5s >/dev/null 2>&1" 300 || { kns describe pod pg | tail -20; fail "Postgres didn't start"; }
# From the session's pod, by its Service's name: Postgres answers a startup message with a message of its protocol, an
# authentication request (R) or an error (E), which is a round trip through Postgres, not just a connection.
pg_reach="node -e \"const s = require('net').connect(5432, 'pg.$ns.svc', () => { const u = Buffer.from('user\\\\0e2e-nobody\\\\0\\\\0'); const h = Buffer.alloc(8); h.writeInt32BE(8 + u.length); h.writeInt32BE(196608, 4); s.write(Buffer.concat([h, u])); }); s.on('data', (d) => { console.log(d[0] === 82 || d[0] === 69 ? 'postgres-' + 'answered' : 'other ' + d[0]); process.exit(); }); s.on('error', (e) => { console.log('no: ' + e.message); process.exit(); }); setTimeout(() => { console.log('no: timeout'); process.exit(); }, 8000);\""
session_until "$pg_reach" 'postgres-answered' 10 || fail "the session couldn't reach Postgres in its namespace"

step "the quota refuses a pod past it, and an approved request raises it in place"
# Postgres has the LimitRange's 512Mi limit; another pod limited to 1Gi goes past the 1Gi quota.
big="printf '%s' '{\"apiVersion\":\"v1\",\"kind\":\"Pod\",\"metadata\":{\"name\":\"big\"},\"spec\":{\"containers\":[{\"name\":\"c\",\"image\":\"ghcr.io/bo0tzz/sloppod-session:dev\",\"imagePullPolicy\":\"Never\",\"command\":[\"sleep\",\"3600\"],\"securityContext\":{\"runAsNonRoot\":true,\"runAsUser\":1000,\"allowPrivilegeEscalation\":false,\"capabilities\":{\"drop\":[\"ALL\"]},\"seccompProfile\":{\"type\":\"RuntimeDefault\"}},\"resources\":{\"limits\":{\"memory\":\"1Gi\"}}}]}}' | ~/kubectl -n $ns create -f - --request-timeout=10s 2>&1; echo \" exit=\$?\""
session_until "$big" 'exit=[0-9]' 1
grep -q 'exceeded quota' <<<"$out" || fail "a pod past the quota wasn't refused by it"
tools=$(jq -nc '[["request_grant", {capability: "namespace", params: {quota: {memory: "2Gi"}}, reason: "e2e: room for a second pod"}]]')
out=$(timeout 300 "$ctlbin" prompt "$id" "$(script 'requested: {result}' "$tools")" --allow)
echo "$out" | tail -3
request=$(get "proposals?session=$id&status=pending" | jq -r '[.[] | select(.kind == "sloppod.grant.request")][0].id // empty')
[[ -n $request ]] || fail "no pending request for more quota"
ctl approve "$request" >/dev/null
until_ok "kns get resourcequota sloppod -o jsonpath='{.spec.hard.limits\.memory}' | grep -qx 2Gi" 60 || fail "the approved quota wasn't applied"
[[ $(kubectl --context "$ctx" get ns "$ns" -o jsonpath='{.metadata.uid}') == "$ns_uid" ]] || fail "the namespace was made again"
kns get pod pg -o name >/dev/null || fail "Postgres went with the quota's change"
[[ $(get "sessions/$id" | jq '[.grants[] | select(.capability == "namespace")] | length') == 1 ]] || fail "the change added a grant"
session_until "$big" 'pod/big created|exit=0' 3 || fail "the raised quota still refused the pod"
kns delete pod big --wait >/dev/null

step "the session can't write a NetworkPolicy, a quota, an outside-facing Service or a probe of another host in its namespace"
for write in "create quota e2e --hard=pods=100" \
  "create service loadbalancer e2e-lb --tcp=80" \
  "create service nodeport e2e-np --tcp=80"; do
  session_until "~/kubectl -n $ns $write --request-timeout=10s 2>&1; echo \" exit=\$?\"" 'exit=[0-9]' 1
  ! grep -q 'exit=0' <<<"$out" || fail "the session could $write"
done
netpol="printf '%s' '{\"apiVersion\":\"networking.k8s.io/v1\",\"kind\":\"NetworkPolicy\",\"metadata\":{\"name\":\"open\"},\"spec\":{\"podSelector\":{},\"egress\":[{}]}}' | ~/kubectl -n $ns create -f - --request-timeout=10s 2>&1; echo \" exit=\$?\""
session_until "$netpol" 'exit=[0-9]' 1
! grep -q 'exit=0' <<<"$out" || fail "the session could write a NetworkPolicy"
# A probe naming a host would have the node's kubelet send it there, past the namespace's policy. Recent Kubernetes'
# PodSecurity refuses it before the chart's admission policy, which holds it on releases that don't.
outward="printf '%s' '{\"apiVersion\":\"v1\",\"kind\":\"Pod\",\"metadata\":{\"name\":\"outward\"},\"spec\":{\"securityContext\":{\"runAsNonRoot\":true,\"runAsUser\":1000,\"seccompProfile\":{\"type\":\"RuntimeDefault\"}},\"containers\":[{\"name\":\"c\",\"image\":\"ghcr.io/bo0tzz/sloppod-session:dev\",\"imagePullPolicy\":\"Never\",\"command\":[\"sleep\",\"3600\"],\"securityContext\":{\"allowPrivilegeEscalation\":false,\"capabilities\":{\"drop\":[\"ALL\"]}},\"livenessProbe\":{\"httpGet\":{\"host\":\"1.1.1.1\",\"port\":80}}}]}}' | ~/kubectl -n $ns create -f - --request-timeout=10s 2>&1; echo \" exit=\$?\""
session_until "$outward" 'exit=[0-9]' 1
! grep -q 'exit=0' <<<"$out" && grep -Eqi 'names no `host`|PodSecurity.*(probe|lifecycle)' <<<"$out" || fail "a pod whose probe names another host wasn't refused"
session_until "~/kubectl -n $ns create service clusterip e2e-ok --tcp=80 --request-timeout=10s 2>&1; echo \" exit=\$?\"" 'exit=0' 1 ||
  fail "the session couldn't make a plain ClusterIP Service"

step "a pod in the namespace reaches only its namespace, not what's outside it"
# The session's own image, with node; any answer, even a refusal, counts as reached, and only Postgres should answer.
probe="const net = require('net'); const tries = [['postgres', 'pg', 5432], ['runtime', 'sloppod.sloppod.svc', 8080], ['apiserver', 'kubernetes.default.svc', 443], ['world', '1.1.1.1', 443]];
Promise.all(tries.map(([name, host, port]) => new Promise((done) => { const s = net.connect(port, host, () => { s.destroy(); done(name + '=reached'); }); s.on('error', () => done(name + '=no')); setTimeout(() => { s.destroy(); done(name + '=no'); }, 4000); })))
  .then((r) => require('dns').lookup('example.com', (e) => { console.log(r.join(' '), e ? 'dns=no' : 'dns=reached'); process.exit(); }));"
kns delete pod e2e-probe --ignore-not-found --wait >/dev/null
jq -n --arg probe "$probe" '{apiVersion: "v1", kind: "Pod", metadata: {name: "e2e-probe"}, spec: {restartPolicy: "Never",
  securityContext: {runAsNonRoot: true, runAsUser: 1000, seccompProfile: {type: "RuntimeDefault"}},
  containers: [{name: "probe", image: "ghcr.io/bo0tzz/sloppod-session:dev", imagePullPolicy: "Never", command: ["node", "-e", $probe],
    securityContext: {allowPrivilegeEscalation: false, capabilities: {drop: ["ALL"]}}}]}}' | kns create -f - >/dev/null
until_ok "kns get pod e2e-probe -o jsonpath='{.status.phase}' | grep -qx Succeeded" 120 || { kns logs e2e-probe; fail "the probe didn't finish"; }
probed=$(kns logs e2e-probe)
echo "$probed"
[[ $probed == "postgres=reached runtime=no apiserver=no world=no dns=no" ]] || fail "a pod in the namespace reached past it"
kns delete pod e2e-probe --wait=false >/dev/null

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

step "the session's namespace outlived parking, and goes when its grant does"
kns get pod pg -o name >/dev/null || fail "parking took the namespace's Postgres"
curl -fsS -X DELETE "$api/sessions/$id/grants/$namespace_grant" >/dev/null
until_ok "! kubectl --context $ctx get ns $ns >/dev/null 2>&1" 300 || fail "the namespace outlived its grant"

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
kubectl --context "$ctx" -n sloppod port-forward deploy/sloppod 18082:8082 >/dev/null 2>&1 &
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
if [[ -z $app ]] && get credentials | jq -e '[.[] | select(.kind == "github-app")] | length > 0' >/dev/null; then
  # Its webhook secret would have to change; the waits' own tests cover this.
  echo "skipped: the user has a GitHub App of their own"
else
  # The App the webhook and pull request steps run as, if the run didn't make one before the fake repository's tools
  # were installed: the fake GitHub's one installation, on e2e/repo.
  if [[ -z $app ]]; then
    key=$(openssl genrsa -traditional 2048 2>/dev/null)
    app=$(post credentials "$(jq -nc --arg key "$key" '{kind: "github-app", name: "e2e-app", config: {app_id: "1"}, secret: $key}')" | jq -r .id)
    app_created=$app
  fi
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

  step "the user rejects a pull request with comments on lines of its diff, and the session is told them"
  ctl wait "$id" --timeout 120
  tools=$(jq -nc '[["propose_pull_request", {title: "e2e change", body: "e2e"}]]')
  out=$(timeout 300 "$ctlbin" prompt "$id" "$(script 'proposed: {result}' "$tools")" --allow)
  echo "$out" | tail -3
  pr=$(get "proposals?session=$id&status=pending" | jq -r '[.[] | select(.kind == "github.pr.create")][0].id // empty')
  [[ -n $pr ]] || fail "no pending pull request"
  get "proposals/$pr" | jq -e '.diff | contains("+++ b/e2e.txt")' >/dev/null || fail "the pull request's diff isn't there"
  version=$(get "proposals/$pr" | jq -r .version)
  rejected=$(jq -nc '{reason: "e2e: tidy it", comments: [{path: "e2e.txt", side: "new", line: 1, end_line: 2, body: "e2e: say hello", suggestion: "hello"}]}')
  status_of() { curl -sS -o /dev/null -w '%{http_code}' -X POST -H 'content-type: application/json' -d "$2" "$api/$1"; }
  [[ $(status_of "proposals/$pr/reject" "$rejected") == 400 ]] || fail "comments without seen weren't refused"
  [[ $(status_of "proposals/$pr/reject?seen=stale" "$rejected") == 409 ]] || fail "comments on a stale version weren't refused"
  get "proposals/$pr" | jq -e '.status == "pending"' >/dev/null || fail "a refused rejection decided the pull request"
  post "proposals/$pr/reject?seen=$version" "$rejected" | jq -e '.status == "rejected"' >/dev/null ||
    fail "rejecting with comments didn't reject the pull request"
  until_ok "ctl log $id | grep -q 'the user rejected your proposal'" 120 || fail "the session wasn't told"
  ctl log "$id" | grep -q '\[c1\] e2e.txt:1-2:' || fail "the notice doesn't give the comment at its lines"

  step "two replicas: an approved proposal is carried out once"
  # The replica the approval reaches carries it out, and every replica's minute sweep (`resume_approved`) carries out
  # what's approved and not yet done; the fake GitHub counts the issues filed.
  ctl wait "$id" --timeout 120
  filed=$(mock issues | jq .filed)
  tools=$(jq -nc '[["propose_issues", {repo: "e2e/repo", issues: [{title: "e2e filed once", body: "e2e"}]}]]')
  out=$(timeout 300 "$ctlbin" prompt "$id" "$(script 'filing: {result}' "$tools")" --allow)
  echo "$out" | tail -3
  filing=$(get "proposals?session=$id&status=pending" | jq -r '[.[] | select(.kind == "github.issue.create")][0].id // empty')
  [[ -n $filing ]] || fail "no pending issue"
  ctl approve "$filing" >/dev/null
  until_ok "get proposals/$filing | jq -e '.status == \"executed\"'" 60 ||
    fail "the issue wasn't filed: $(get "proposals/$filing" | jq -c '{status, error}')"
  # Past both replicas' next sweeps, then a turn that takes the outcome's news.
  sleep 65
  out=$(timeout 300 "$ctlbin" prompt "$id" "$(script 'counted')" --allow)
  [[ $(mock issues | jq .filed) == $((filed + 1)) ]] || fail "the issue was filed $(($(mock issues | jq .filed) - filed)) times"
  told=$(ctl log "$id" | grep -c 'your proposal (issue "e2e filed once" on e2e/repo) was approved' || true)
  [[ $told == 1 ]] || fail "the proposal's outcome was told $told times"
  curl -fsS -X DELETE "$api/credentials/$app" >/dev/null
  app_created=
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
grep -q 'its first run, just now, failed: GET https://example.com/ was refused (403): sloppod: this session holds no grant that reaches example.com' <<<"$out" ||
  fail "the check's request to a host outside its grants wasn't refused"
get "sessions/$id/waits" | jq -e --arg w "$denied" '.[] | select(.id == $w) | .check.failures == 1 and (.check.runs[0].error | test("holds no grant that reaches example.com"))' >/dev/null ||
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

# The pod of the live replica that owns session `$1` (ADR 38): its lease's replica, by the address that replica
# registered, which is its pod's IP.
owner_pod() {
  local ip
  ip=$(k exec deploy/postgres -- psql -U sloppod -tAc "select r.address from session_owners o
    join runtime_replicas r on r.id = o.replica_id
    where o.session_id = '$1' and r.heartbeat_at > now() - interval '20 seconds'")
  [[ -n $ip ]] || return 1
  k get pod -l "$selector" -o json | jq -er --arg ip "$ip" \
    'first(.items[] | select(.status.podIP == $ip and .metadata.deletionTimestamp == null) | .metadata.name)'
}
# A ready replica's pod other than `$1`.
other_pod() {
  k get pod -l "$selector" -o json | jq -er --arg not "$1" 'first(.items[] | select(.metadata.name != $not
    and .metadata.deletionTimestamp == null and any(.status.conditions[]?; .type == "Ready" and .status == "True"))
    | .metadata.name)'
}

step "two replicas: the UI and REST reach a session through the replica that doesn't own it"
k rollout status deploy/sloppod --timeout 5m
ctl wait "$id" --timeout 120
until_ok "owner_pod $id" 120 || fail "no live replica owns the session"
owner=$(owner_pod "$id")
other=$(other_pod "$owner") || fail "no second replica: $(k get pod -l "$selector" -o wide)"
echo "owned by $owner, reached through $other"
forward "pod/$other"
out=$(timeout 300 "$ctlbin" prompt "$id" "$(script 'through the other: {result}' "$(bash_tool 'echo forwarded')")" --allow)
echo "$out" | tail -3
grep -q 'through the other: forwarded' <<<"$out" || fail "a prompt through the replica that doesn't own the session wasn't answered"
[[ $(owner_pod "$id") == "$owner" ]] || fail "the session moved to the replica its UI is on"
ctl log "$id" | grep -q 'through the other: forwarded' || fail "the log read through the other replica doesn't have the answer"
ctl wait "$id" --timeout 120
post "sessions/$id/park" >/dev/null
until_ok "phase_is parked" 120 || fail "parking through the replica that doesn't own the session didn't park it"
out=$(timeout 600 "$ctlbin" prompt "$id" "$(script 'woken through the other after {prompts}')" --allow)
echo "$out" | tail -3
grep -Eq 'woken through the other after [0-9]+' <<<"$out" || fail "a prompt through the other replica didn't wake the session"

step "two replicas: a wait's notice is sent once"
# Every replica's tick looks for waits to fire; each wait must fire on one of them.
ctl wait "$id" --timeout 120
tools=$(jq -nc '[["wait_for", {reason: "e2e: once", until: "20s"}]]')
out=$(timeout 300 "$ctlbin" prompt "$id" "$(script 'once: {result}' "$tools")" --allow)
echo "$out" | tail -3
once_wait=$(wait_id "$out")
[[ -n $once_wait ]] || fail "wait_for didn't set a wait"
until_ok "ctl log $id | grep -q 'your wait $once_wait (\"e2e: once\") fired'" 300 || fail "the wait didn't fire"
until_ok "! phase_is parked" 120 || fail "the session wasn't woken"
ctl wait "$id" --timeout 120
# Many ticks (SLOPPOD_WAIT_TICK) later, on both replicas.
sleep 20
fired=$(ctl log "$id" | grep -c "your wait $once_wait (\"e2e: once\") fired" || true)
[[ $fired == 1 ]] || fail "the wait's notice was sent $fired times"

step "two replicas: the owner is killed mid-turn, and the session carries on from the other"
ctl wait "$id" --timeout 120
until_ok "owner_pod $id" 120 || fail "no live replica owns the session"
owner=$(owner_pod "$id")
other=$(other_pod "$owner") || fail "no second replica: $(k get pod -l "$selector" -o wide)"
echo "killing $owner; the UI is on $other"
forward "pod/$other"
# A UI that stays connected to the surviving replica throughout, following the session's updates.
followed=$(mktemp)
"$ctlbin" log "$id" --follow >"$followed" 2>&1 &
follower=$!
until_ok "grep -q 'once: ' $followed" 60 || fail "the following UI didn't load the session: $(cat "$followed")"
timeout 600 "$ctlbin" prompt "$id" "$(script 'carried on from the other: {result}' "$(bash_tool 'echo survived')" true)" \
  --allow >/dev/null 2>&1 &
until_ok "mock held | jq -e '.held > 0'" 120 || fail "the model wasn't asked"
first=$(mock held | jq '.ids[0]')
k delete pod "$owner" --grace-period=0 --force >/dev/null 2>&1
# The held answer's caller dies with the replica, before anything is let go. The agent asks again once its link is
# back, on a live replica; that answer is let go.
until_ok "mock held | jq -e --argjson id $first 'all(.ids[]; . != \$id)'" 60 || fail "the held request outlived its replica"
until_ok "mock release >/dev/null; grep -q 'carried on from the other: survived' $followed" 300 ||
  fail "the UI on the surviving replica didn't see the turn carry on after its owner was killed: $(tail -20 "$followed")"
kill "$follower" 2>/dev/null || true
rm -f "$followed"
now=$(owner_pod "$id") || fail "no live replica owns the session after its owner was killed"
[[ $now != "$owner" ]] || fail "the killed replica still owns the session"
echo "now owned by $now"
k rollout status deploy/sloppod --timeout 5m
forward

step "a rolling deploy mid-turn: the session is handed over, and its turn carries on"
ctl wait "$id" --timeout 120
rolling=$(k get deploy sloppod -o jsonpath='{.spec.strategy.type} {.spec.strategy.rollingUpdate.maxSurge} {.spec.strategy.rollingUpdate.maxUnavailable}')
[[ $rolling == "RollingUpdate 1 0" ]] || fail "the chart doesn't roll the runtime one surged pod at a time: $rolling"
k get pdb sloppod >/dev/null || fail "the chart has no PodDisruptionBudget for two replicas"
# The model's first answer is held while the deploy rolls, and let go once the session has moved: its owner, stopping,
# hands it to another replica as it drains (ADR 38), which carries the turn on without relaunching the agent, and lets
# that answer finish before it exits. (A slow command wouldn't hold the turn open: Claude Code moves one to the
# background after 15 seconds.)
until_ok "owner_pod $id" 120 || fail "no live replica owns the session"
old=$(owner_pod "$id")
old_ip=$(k get pod "$old" -o jsonpath='{.status.podIP}')
restarts=$(ctl log "$id" | grep -c 'the runtime restarted' || true)
timeout 600 "$ctlbin" prompt "$id" "$(script 'carried on: {result}' "$(bash_tool 'echo slept')" true)" --allow >/dev/null 2>&1 &
until_ok "mock held | jq -e '.held > 0'" 120 || fail "the model wasn't asked"
held_id=$(mock held | jq '.ids[0]')
k rollout restart deploy/sloppod >/dev/null
until_ok "k get pod $old -o jsonpath='{.metadata.deletionTimestamp}' | grep -q ." 120 || fail "the runtime wasn't stopped"
# The lease moves to a live replica while the old one is still there, holding the answer: a handoff, not a takeover
# after it exited.
lease_moved() {
  local ip
  ip=$(k exec deploy/postgres -- psql -U sloppod -tAc "select r.address from session_owners o
    join runtime_replicas r on r.id = o.replica_id
    where o.session_id = '$id' and r.heartbeat_at > now() - interval '20 seconds' and not r.draining")
  [[ -n $ip && $ip != "$old_ip" ]]
}
until_ok lease_moved 40 || fail "the stopping replica didn't hand the session over"
k get pod "$old" >/dev/null 2>&1 || fail "the old replica exited before the session was handed over"
# The answer held from before the roll is still the one held: the old replica didn't cut it, and no retry took its place.
mock held | jq -e --argjson id "$held_id" 'any(.ids[]; . == $id)' >/dev/null ||
  fail "the answer in flight through the stopping replica was cut before the session was handed over"
mock release >/dev/null
k rollout status deploy/sloppod --timeout 5m
forward
until_ok "ctl log $id | grep -q 'carried on: slept'" 300 || fail "the turn didn't carry on through the rolling deploy"
now=$(owner_pod "$id") || fail "no live replica owns the session after the deploy"
[[ $now != "$old" ]] || fail "the stopped replica still owns the session"
after=$(ctl log "$id" | grep -c 'the runtime restarted' || true)
[[ $after == "$restarts" ]] || fail "the rolling deploy cut the turn off rather than handing the session over"

step "clean up"
curl -fsS -X DELETE "$api/sessions/$id" >/dev/null
curl -fsS -X DELETE "$api/sessions/$id2" >/dev/null
id2=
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
