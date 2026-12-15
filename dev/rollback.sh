#!/usr/bin/env bash
# A rollback end to end (docs/deploy.md, "Rolling back"), on a kind cluster from up.sh that doesn't have the release
# yet. It installs the chart and images of the newest earlier main commit that has published images, upgrades to this
# commit with deploy.sh, starts a session there, runs `helm rollback` to the first revision and checks what a rollback
# has to leave working:
# - the earlier runtime gets ready on the newer one's database (the migrator's `ignore_missing`);
# - Helm puts the chart's Services back as the earlier revision had them: it deletes a Service only the newer one has,
#   and puts back a port it removed;
# - the earlier runtime rewrites the shared CiliumEnvoyConfig into its own shape;
# - the earlier chart's Helm test passes, if it has one;
# - the session the newer release started still answers, and its egress through its Envoy listener is answered by the
#   authorizer (a 403), not Envoy's 503.
# Then it rolls forward again with deploy.sh, where the session answers again, and leaves the release on this commit
# for e2e.sh. CI runs it in place of deploy.sh on pull requests.
#
# SLOPPOD_ROLLBACK_FROM (a full commit hash with published images) picks the commit rolled back to. With
# SLOPPOD_ROLLBACK_TO, another such commit, it upgrades to that one's chart and images rather than this commit's, and
# skips the session (dev/mock-model.yaml needs this commit's session image): for trying a rollback between two
# releases. SLOPPOD_ROLLBACK_FORGET_MIGRATIONS=1 deletes the newer release's migrations from `_sqlx_migrations`
# before the rollback, so a release from before `ignore_missing` (#871) starts on the schema.
set -euo pipefail

name=${SLOPPOD_KIND_NAME:-sloppod}
ctx=kind-$name
here=$(cd "$(dirname "$0")" && pwd)
root=$(dirname "$here")
state=${SLOPPOD_DEV_STATE:-$here/.state}
export HELM_CACHE_HOME=$state/helm/cache HELM_CONFIG_HOME=$state/helm/config HELM_DATA_HOME=$state/helm/data
port=${SLOPPOD_E2E_PORT:-18081}
export SLOPPOD_URL=http://localhost:$port
api=$SLOPPOD_URL/api/v1
k() { kubectl --context "$ctx" -n sloppod "$@"; }
h() { helm --kube-context "$ctx" -n sloppod "$@"; }
ctlbin=${SLOPPODCTL:-$root/target/debug/sloppodctl}
step() { printf '\n== %s\n' "$*"; }
fail() { printf 'FAIL: %s\n' "$*" >&2; exit 1; }
get() { curl -fsS "$api/$1"; }
post() { curl -fsS -X POST -H 'content-type: application/json' -d "${2:-"{}"}" "$api/$1"; }
until_ok() {
  local deadline=$((SECONDS + $2))
  until eval "$1" >/dev/null 2>&1; do
    ((SECONDS < deadline)) || return 1
    sleep 3
  done
}
forwarder=
forward() {
  if [[ -n $forwarder ]]; then
    kill "$forwarder" 2>/dev/null || true
    wait "$forwarder" 2>/dev/null || true
  fi
  kubectl --context "$ctx" -n sloppod port-forward svc/sloppod "$port:8080" >/dev/null 2>&1 &
  forwarder=$!
  until_ok 'kill -0 $forwarder && get me' 60 || fail "the runtime isn't answering"
}
forgotten=
# Puts back the migrations forgotten for the rollback (SLOPPOD_ROLLBACK_FORGET_MIGRATIONS), on the way forward or out:
# their tables are still there, so the newer release running them again would fail.
remember_migrations() {
  [[ -n $forgotten ]] || return 0
  k exec deploy/postgres -- psql -U sloppod -v ON_ERROR_STOP=1 -1 \
    -c "insert into _sqlx_migrations select * from _sqlx_migrations_forgotten" -c "drop table _sqlx_migrations_forgotten"
  forgotten=
}
trap '[[ -n $forwarder ]] && { kill $forwarder 2>/dev/null || true; }; remember_migrations' EXIT

# Whether both images of a commit are on ghcr.io (publish.yml pushes them once main's CI passes): only a 404 says
# they aren't; anything else is tried again a few times, then fails the run.
published() {
  local repo token code tries
  for repo in sloppod sloppod-session; do
    for tries in 1 2 3 4 5; do
      code=$(token=$(curl -fsS "https://ghcr.io/token?scope=repository:bo0tzz/$repo:pull" | jq -er .token) &&
        curl -sS -o /dev/null -w '%{http_code}' -I -H "Authorization: Bearer $token" \
          -H 'Accept: application/vnd.oci.image.index.v1+json, application/vnd.oci.image.manifest.v1+json, application/vnd.docker.distribution.manifest.list.v2+json, application/vnd.docker.distribution.manifest.v2+json' \
          "https://ghcr.io/v2/bo0tzz/$repo/manifests/$1") || code=error
      [[ $code == 200 || $code == 404 ]] && break
      sleep $((tries * 5))
    done
    [[ $code == 404 ]] && return 1
    [[ $code == 200 ]] || fail "ghcr.io answered $code for $repo:$1"
  done
}
have_commit() { git -C "$root" cat-file -e "$1^{commit}" 2>/dev/null || git -C "$root" fetch -q --depth 1 origin "$1"; }

step "the commits"
from=${SLOPPOD_ROLLBACK_FROM:-}
if [[ -z $from ]]; then
  # Where main's history starts for this commit: on a pull request CI checks out its merge into main, whose first
  # parent is main's tip; elsewhere, where the branch left main (or main's commit before HEAD, when HEAD is on main).
  if [[ ${GITHUB_EVENT_NAME:-} == pull_request ]]; then
    start=$(git -C "$root" rev-parse HEAD^1)
  else
    git -C "$root" fetch -q origin main
    start=$(git -C "$root" merge-base HEAD FETCH_HEAD)
    [[ $start != "$(git -C "$root" rev-parse HEAD)" ]] || start=$(git -C "$root" rev-parse HEAD^1)
  fi
  # Main's newest commits may not be published yet, so it goes back along main until one is, deepening a shallow
  # checkout (CI's) as it goes.
  checked=0
  while [[ -z $from ]]; do
    commits=$(git -C "$root" rev-list --first-parent "$start" | tail -n +$((checked + 1)))
    for commit in $commits; do
      checked=$((checked + 1))
      if published "$commit"; then
        from=$commit
        break
      fi
      echo "$commit has no published images"
    done
    [[ -z $from ]] || break
    [[ $(git -C "$root" rev-parse --is-shallow-repository) == true ]] ||
      fail "no commit of main's before $start has published images; set SLOPPOD_ROLLBACK_FROM"
    ((checked < 300)) || fail "none of main's last 300 commits has published images; set SLOPPOD_ROLLBACK_FROM"
    git -C "$root" fetch -q --depth $((checked + 50)) origin "$start"
  done
fi
published "$from" || fail "$from has no published images"
have_commit "$from"
to=${SLOPPOD_ROLLBACK_TO:-}
if [[ -n $to ]]; then
  published "$to" || fail "$to has no published images"
  have_commit "$to"
fi
echo "rolling back to $(git -C "$root" log -1 --format='%h %s' "$from")"
echo "from ${to:-this commit ($(git -C "$root" rev-parse --short HEAD))}"

h status sloppod >/dev/null 2>&1 &&
  fail "the release is already installed; use a cluster of its own: SLOPPOD_KIND_NAME=rollback dev/up.sh"

# A published commit's chart and dev values, with its images, pulled by the node rather than loaded.
install_commit() {
  local dir=$state/rollback/$1
  rm -rf "$dir"
  mkdir -p "$dir"
  git -C "$root" archive "$1" charts/sloppod dev/values.yaml | tar -x -C "$dir"
  docker exec "$name-control-plane" crictl pull "ghcr.io/bo0tzz/sloppod:$1" >/dev/null
  docker exec "$name-control-plane" crictl pull "ghcr.io/bo0tzz/sloppod-session:$1" >/dev/null
  h upgrade --install sloppod "$dir/charts/sloppod" -f "$dir/dev/values.yaml" \
    --set "image.tag=$1" --set image.pullPolicy=IfNotPresent \
    --set "session.image.tag=$1" --set session.image.pullPolicy=IfNotPresent --wait --timeout 5m
  k rollout status deploy/sloppod --timeout 5m
}
runtime_image() { k get deploy sloppod -o jsonpath='{.spec.template.spec.containers[0].image}'; }
# The chart's Services as the cluster has them: each one's name, whether it's headless, and its ports.
services() {
  k get svc -l app.kubernetes.io/instance=sloppod -o json |
    jq -cS '[.items[] | {name: .metadata.name, headless: (.spec.clusterIP == "None"), selector: .spec.selector,
      ports: [.spec.ports[] | {name, port, protocol, targetPort, appProtocol}]}] | sort_by(.name)'
}
# The shared CiliumEnvoyConfig's shape: everything but the listeners' certificate, which each write issues anew.
envoy_config() {
  k get ciliumenvoyconfig sloppod-egress -o json |
    jq -cS '{annotations: (.metadata.annotations // {} | with_entries(select(.key | startswith("cec.cilium.io")))),
      spec: (.spec | .resources |= map(select(."@type" | endswith(".Secret") | not)))}'
}
# The listeners' certificate, which each write issues anew: it changes only when a runtime writes the config.
envoy_cert() {
  local cert
  cert=$(k get ciliumenvoyconfig sloppod-egress -o json |
    jq -er '.spec.resources[] | select(."@type" | endswith(".Secret")) | .tls_certificate.certificate_chain.inline_string') &&
    [[ -n $cert ]] && sha256sum <<<"$cert"
}
# Whether the certificate was read, and differs from `$cert`.
new_cert() { local now; now=$(envoy_cert) && [[ $now != "$cert" ]]; }

if [[ -z $to && ! -x $ctlbin ]]; then
  fail "no sloppodctl at $ctlbin: build it (cargo build -p sloppod-cli) or set SLOPPODCTL"
fi

step "install $from"
# The tool store's volumes, as deploy.sh makes them.
docker exec "$name-control-plane" sh -c 'mkdir -p /var/local/sloppod/tool-store /var/local/sloppod/tool-store-cache && chown 1000:1000 /var/local/sloppod/tool-store /var/local/sloppod/tool-store-cache'
kubectl --context "$ctx" apply -f "$here/tool-store.yaml"
# The namespace dev/values.yaml offers to `kube` grants, as deploy.sh makes it: the chart binds the runtime a Role in it.
kubectl --context "$ctx" create namespace e2e-kube --dry-run=client -o yaml | kubectl --context "$ctx" apply -f - >/dev/null
install_commit "$from"
[[ $(h history sloppod -o json | jq length) == 1 ]] || fail "the install isn't the release's first revision"
services_before=$(services)
echo "services: $services_before"
until_ok envoy_config 120 || fail "the runtime didn't write the shared CiliumEnvoyConfig"
envoy_before=$(envoy_config)
# The migrations the earlier release applied, so the rollback can forget exactly the ones the newer one added.
applied=$(k exec deploy/postgres -- psql -U sloppod -tAc "select string_agg(version::text, ',') from _sqlx_migrations")

step "upgrade to ${to:-this commit}"
cert=$(envoy_cert)
if [[ -n $to ]]; then
  install_commit "$to"
else
  "$here/deploy.sh"
fi
echo "services: $(services)"
until_ok new_cert 120 || fail "the newer runtime didn't write the shared CiliumEnvoyConfig"
if [[ $(envoy_config) == "$envoy_before" ]]; then
  echo "the shared CiliumEnvoyConfig has the same shape in both"
else
  echo "the shared CiliumEnvoyConfig changed shape; before:"
  echo "$envoy_before"
  echo "after:"
  envoy_config
fi

id=
if [[ -z $to ]]; then
  step "a session starts on the newer release"
  # As e2e.sh does: the scripted model, and an endpoint credential for it.
  script() {
    jq -rn --argjson tools "${2:-[]}" --arg say "$1" '"e2e:" + ({tools: $tools, say: $say, hold: false} | tojson) + ":e2e"'
  }
  bash_tool() { jq -nc --arg c "$1" '[["Bash", {command: $c, description: "e2e"}]]'; }
  # With the fake repository's files beside the script: the mock builds its repository from them at startup, and
  # serves it whether or not this request's session has one (dev/e2e-repo).
  k create configmap mock-model --from-file="$here/mock-model.js" --from-file="$here/e2e-repo/mise.toml" \
    --from-file="$here/e2e-repo/mise.lock" --dry-run=client -o yaml | k apply -f - >/dev/null
  k apply -f "$here/mock-model.yaml" >/dev/null
  k rollout status deploy/mock-model --timeout 3m
  forward
  credential=$(get credentials | jq -r '[.[] | select(.kind == "endpoint" and .name == "e2e-mock")][0].id // empty')
  if [[ -z $credential ]]; then
    credential=$(post credentials "$(jq -nc '{kind: "endpoint", name: "e2e-mock", secret: "e2e",
      config: {url: "http://mock-model:8000", models: ["mock"], context_windows: {mock: 200000}}}')" | jq -r .id)
  fi
  id=$(post sessions "$(jq -nc --arg p "$(script 'p{prompts}ng')" --arg m "endpoint:$credential:mock" \
    '{prompt: $p, title: "e2e rollback", model: $m}')" | jq -r .id)
  echo "$id"
  until_ok '"$ctlbin" log "$id" | grep -q p1ng' 600 || fail "the first message wasn't answered"
  "$ctlbin" wait "$id" --timeout 120
  # github.com goes through the session's Envoy listener, so its refusal comes from the authorizer, with a 403; Envoy
  # answers 503 when it can't reach one. Granted on the newer release, so the earlier one finds it in place.
  # A new session may hold it already.
  get "sessions/$id" | jq -e '[.grants[].capability] | index("github")' >/dev/null ||
    post "sessions/$id/grants" '{"capability": "github"}' >/dev/null
  get "sessions/$id" | jq -e '[.grants[].capability] | index("packages")' >/dev/null ||
    post "sessions/$id/grants" '{"capability": "packages"}' >/dev/null
  curl_github='host=github.com; curl -sS -X POST -w " status=%{http_code}" --retry 10 --retry-delay 3 --retry-all-errors --max-time 15 "https://$host/e2e/repo"; echo " exit=$?"'
  egress() {
    "$ctlbin" wait "$id" --timeout 300 || return
    out=$(timeout 300 "$ctlbin" prompt "$id" "$(script 'authz {result}' "$(bash_tool "$curl_github")")" --allow) || return
    echo "$out" | tail -3
    # The github policy's refusal, not the generic one a listener that names no session gets.
    grep -q 'status=403' <<<"$out" && grep -q 'POST /e2e/repo on github.com is refused' <<<"$out"
  }
  # A direct host (`packages`) through the supervisor's HTTPS proxy: after the rollback the earlier release sends its 443
  # straight to the registry, which the newer supervisor must still reach in TLS, never in plain.
  # The session's pod isn't restarted by the rollback, so it still runs the newer image.
  curl_direct='echo "proxy=$HTTPS_PROXY"; host=registry.npmjs.org; curl -sS -o /dev/null -w "status=%{http_code}" --retry 5 --retry-delay 3 --retry-all-errors --max-time 15 "https://$host/"; echo " exit=$?"'
  direct() {
    "$ctlbin" wait "$id" --timeout 300 || return
    out=$(timeout 300 "$ctlbin" prompt "$id" "$(script 'direct {result}' "$(bash_tool "$curl_direct")")" --allow) || return
    echo "$out" | tail -3
    # The newer supervisor's proxy, in the pod the newer release started: an earlier image sets no HTTPS_PROXY.
    grep -q 'proxy=http://127.0.0.1:7812' <<<"$out" && grep -q 'status=200' <<<"$out"
  }
  answers() {
    "$ctlbin" wait "$id" --timeout 300 || return
    out=$(timeout 600 "$ctlbin" prompt "$id" "$(script "$1 {prompts}")" --allow) || return
    echo "$out" | tail -3
    grep -Eq "$1 [0-9]+" <<<"$out"
  }
  egress || fail "the authorizer didn't decide the session's request on the newer release"
  direct || fail "a direct host didn't answer on the newer release"
fi

if [[ ${SLOPPOD_ROLLBACK_FORGET_MIGRATIONS:-} == 1 ]]; then
  step "forget the newer release's migrations"
  forgotten=1
  k exec deploy/postgres -- psql -U sloppod -v ON_ERROR_STOP=1 -1 -c "create table _sqlx_migrations_forgotten as select * from _sqlx_migrations where version not in ($applied)" \
    -c "delete from _sqlx_migrations where version not in ($applied) returning version, description"
fi

step "roll back to $from"
cert=$(envoy_cert)
h rollback sloppod 1 --wait --timeout 5m || fail "the rollback failed; the runtime: $(k logs deploy/sloppod --tail 50 2>&1)"
k rollout status deploy/sloppod --timeout 5m || fail "the earlier runtime didn't get ready"
[[ $(runtime_image) == "ghcr.io/bo0tzz/sloppod:$from" ]] || fail "the runtime runs $(runtime_image)"

step "the Services are the earlier revision's"
services_after=$(services)
echo "services: $services_after"
[[ $services_after == "$services_before" ]] || fail "the Services differ from the earlier revision's: $services_before"

step "the earlier runtime writes the shared CiliumEnvoyConfig in its own shape"
# A runtime from #755 on writes it once the newer replica's lease lapses, within about 20 seconds. A new certificate
# says it was written since the rollback, so the shape checked is the earlier runtime's write, not what the newer left.
until_ok 'new_cert && [[ $(envoy_config) == "$envoy_before" ]]' 120 ||
  fail "the shared CiliumEnvoyConfig isn't in the earlier runtime's shape: $(envoy_config)"

step "the earlier chart's Helm test"
h test sloppod --logs --timeout 5m

if [[ -n $id ]]; then
  forward
  step "the session the newer release started still answers"
  answers 'rolled back' || fail "the session didn't answer after the rollback"

  step "and its egress is answered by the authorizer"
  egress || fail "the authorizer didn't decide the session's request after the rollback"

  step "and a direct host still answers, in TLS"
  direct || fail "a direct host didn't answer after the rollback"
fi

step "roll forward again"
remember_migrations
if [[ -n $to ]]; then
  install_commit "$to"
else
  "$here/deploy.sh"
fi
if [[ -n $id ]]; then
  forward
  answers 'forward' || fail "the session didn't answer after rolling forward"
  curl -fsS -X DELETE "$api/sessions/$id" >/dev/null
fi
echo PASS
