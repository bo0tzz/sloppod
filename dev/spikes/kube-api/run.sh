#!/usr/bin/env bash
# Spike for #585: can a session reach the API server through a per-session Envoy listener (ADR 11), with the token
# attached there instead of mounted in the pod? Builds its own two-node kind cluster with the dev cluster's Cilium
# (dev/cilium-values.yaml), runs kubectl, helm and flux in a pod fenced like a session, and prints a results table.
# Nothing fails the script: every check's outcome and output are recorded, to be read.
set -uo pipefail

here=$(cd "$(dirname "$0")" && pwd)
dev=$(cd "$here/../.." && pwd)
name=kube-spike
ctx=kind-$name
out=${SPIKE_OUT:-$(mktemp -d)}
mkdir -p "$out/logs"
results=$out/results.md
k() { kubectl --context "$ctx" "$@"; }
log() { echo "== $(date -u +%H:%M:%S) $*"; }

# t <id> <what> <command run in the pod> [<check run on the output, $f is the log>]
pod=proxied
t() {
  local id=$1 what=$2 cmd=$3 check=${4:-true} start end status f
  f="$out/logs/$id.log"
  start=$(date +%s%N)
  k -n sessions exec "$pod" -- bash -c "$cmd" > "$f" 2>&1
  status=$?
  end=$(date +%s%N)
  if [ $status = 0 ] && (export f; bash -c "$check") >> "$f" 2>&1; then verdict=pass; else verdict="**FAIL** ($status)"; fi
  printf '| %s | %s | %s | %d ms | `%s` |\n' "$id" "$what" "$verdict" $(((end - start) / 1000000)) \
    "$(grep -v '^\s*$' "$f" | tail -1 | cut -c1-120 | tr '|`' '/'"'")" >> "$results"
  log "$id $verdict: $what"
  sed 's/^/    /' "$f" | tail -20
}
bin() { mise which "$1" 2> /dev/null || command -v "$1"; }
note() { echo "$*" >> "$results"; }

# --- The cluster ----------------------------------------------------------------------------------------------------
if ! kind get clusters | grep -qx "$name"; then
  kind create cluster --name "$name" --config "$here/kind.yaml" --wait 0s
fi
for node in $(kind get nodes --name "$name"); do docker exec "$node" sysctl -qw net.ipv4.conf.all.src_valid_mark=0; done
helm upgrade --install cilium cilium --repo https://helm.cilium.io --version 1.20.4 \
  --kube-context "$ctx" -n kube-system -f "$dev/cilium-values.yaml" --set k8sServiceHost="$name-control-plane" \
  --wait --timeout 10m
k wait --for=condition=Ready nodes --all --timeout 5m

if command -v flux > /dev/null; then
  flux install --context "$ctx" --components=source-controller,helm-controller > "$out/logs/flux-install.log" 2>&1 ||
    echo "flux install failed"
fi

k create namespace sessions --dry-run=client -o yaml | k apply -f -
k create namespace app --dry-run=client -o yaml | k apply -f -
k -n sessions create serviceaccount session-a --dry-run=client -o yaml | k apply -f -
grant() {
  k -n app create rolebinding session-a --clusterrole=admin --serviceaccount=sessions:session-a \
    --dry-run=client -o yaml | k apply -f -
}
grant

# --- Certificates and the in-cluster config the session pods get ----------------------------------------------------
certs=$out/certs
mkdir -p "$certs"
apiserver_ip=$(k get svc kubernetes -o jsonpath='{.spec.clusterIP}')
openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:P-256 -nodes -days 2 -subj /CN=spike-ca \
  -keyout "$certs/ca-key.pem" -out "$certs/ca.pem" 2> /dev/null
openssl req -newkey ec -pkeyopt ec_paramgen_curve:P-256 -nodes -subj /CN=kubernetes \
  -keyout "$certs/key.pem" -out "$certs/cert.csr" 2> /dev/null
printf 'subjectAltName=IP:%s,DNS:kubernetes,DNS:kubernetes.default,DNS:kubernetes.default.svc\n' "$apiserver_ip" \
  > "$certs/san.ext"
openssl x509 -req -in "$certs/cert.csr" -CA "$certs/ca.pem" -CAkey "$certs/ca-key.pem" -CAcreateserial -days 2 \
  -extfile "$certs/san.ext" -out "$certs/cert.pem" 2> /dev/null
k -n sessions get configmap kube-root-ca.crt -o jsonpath='{.data.ca\.crt}' > "$certs/cluster-ca.crt"
k -n sessions create token session-a --duration 2h > "$certs/token"
k -n sessions create configmap in-cluster --from-file=ca.crt="$certs/ca.pem" \
  --from-literal=token=placeholder-the-listener-replaces --from-literal=namespace=app \
  --dry-run=client -o yaml | k apply -f -

listener() { "$here/envoy.sh" "$certs" "$1" "$2" | k apply -f -; }
listener "" 900s

k apply -f "$here/pods.yaml"
k -n sessions wait --for=condition=Ready pod --all --timeout 5m
k -n app wait --for=condition=Ready pod/ticker --timeout 5m

# Tools go in before the fence, while the pods can still reach the internet.
for p in proxied proxied-cp direct; do
  k -n sessions exec "$p" -- apk add --no-cache -q bash curl coreutils util-linux-misc tar
  for tool in kubectl helm flux; do
    if path=$(bin "$tool"); then
      k -n sessions cp "$path" "$p:/usr/local/bin/$tool" -c c
      k -n sessions exec "$p" -- chmod +x "/usr/local/bin/$tool"
    fi
  done
done
k apply -f "$here/policies.yaml"
sleep 10

{
  echo "# Kube API through the egress listener: spike results"
  echo
  echo "- $(kubectl version --context "$ctx" 2> /dev/null | tr '\n' ' ')"
  echo "- Cilium 1.20.4 ($(k -n kube-system get ds cilium -o jsonpath='{.spec.template.spec.containers[0].image}'))"
  echo "- API server ClusterIP $apiserver_ip"
  echo
  echo "| id | check | result | time | last line |"
  echo "|---|---|---|---|---|"
} > "$results"

# --- Phase A: the listener as sloppod writes it today, without upgrades --------------------------------------------
note "| | **A: listener without \`upgrade_configs\`** | | | |"
t a-whoami "auth whoami: the listener's token, not the placeholder" \
  'kubectl auth whoami -o jsonpath="{.status.userInfo.username}"; echo' \
  'grep -q system:serviceaccount:sessions:session-a "$f"'
t a-env "KUBERNETES_SERVICE_HOST set with enableServiceLinks false" 'env | grep ^KUBERNETES_SERVICE'
t a-get "get pods in app" 'kubectl get pods -n app'
t a-forbidden "get pods in kube-system is refused by RBAC" \
  'kubectl get pods -n kube-system 2>&1; true' 'grep -q Forbidden "$f"'
t a-node-port "a connection straight to the node's 6443 lands on the listener too" \
  'node=$(kubectl get --raw /api/v1/namespaces/default/endpoints/kubernetes | grep -o "\"ip\":\"[0-9.]*\"" | head -1 | cut -d\" -f4); echo node $node; curl -skv --max-time 5 -o /dev/null https://$node:6443/version 2>&1 | grep -i -e issuer -e "^< HTTP"' \
  'grep -q spike-ca "$f"'
t a-logs-f "logs -f for 20s" 'timeout 20 kubectl logs -f ticker; [ $? = 124 ]' '[ $(wc -l < "$f") -ge 15 ]'
t a-exec-ws "exec over WebSocket" 'kubectl exec ticker -- echo exec-ok' 'grep -q exec-ok "$f"'
t a-exec-spdy "exec over SPDY" 'KUBECTL_REMOTE_COMMAND_WEBSOCKETS=false kubectl exec ticker -- echo exec-ok' \
  'grep -q exec-ok "$f"'
t a-pf "port-forward" \
  'kubectl port-forward pod/ticker 18080:8080 & sleep 4; curl -s --max-time 5 localhost:18080/; kill %1' \
  'grep -q hello-from-ticker "$f"'

# --- Phase B: upgrades carried -----------------------------------------------------------------------------------
listener "websocket,spdy/3.1" 900s
sleep 10
note "| | **B: \`upgrade_configs\` websocket and spdy/3.1** | | | |"
t b-exec-ws "exec over WebSocket" 'kubectl exec ticker -- echo exec-ok' 'grep -q exec-ok "$f"'
t b-exec-spdy "exec over SPDY" 'KUBECTL_REMOTE_COMMAND_WEBSOCKETS=false kubectl exec ticker -- echo exec-ok' \
  'grep -q exec-ok "$f"'
t b-exec-stdin "exec -i, 1 MiB through stdin and back" \
  'head -c 1048576 /dev/urandom > /tmp/blob; sha256sum < /tmp/blob; kubectl exec -i ticker -- cat < /tmp/blob | sha256sum' \
  '[ $(sort -u "$f" | wc -l) = 1 ]'
t b-exec-tty "exec -it, under a pty" \
  'script -qec "kubectl exec -it ticker -- sh -c \"tty; stty size\"" /dev/null' 'grep -q /dev/pts "$f"'
t b-attach "attach for 5s" 'timeout 5 kubectl attach ticker; true' 'grep -q UTC "$f"'
t b-pf-ws "port-forward over WebSocket" \
  'kubectl port-forward pod/ticker 18080:8080 & sleep 4; for i in 1 2 3; do curl -s --max-time 5 localhost:18080/; done; kill %1' \
  '[ $(grep -c hello-from-ticker "$f") = 3 ]'
t b-pf-spdy "port-forward over SPDY" \
  'KUBECTL_PORT_FORWARD_WEBSOCKETS=false kubectl port-forward pod/ticker 18081:8080 & sleep 4; curl -s --max-time 5 localhost:18081/; kill %1' \
  'grep -q hello-from-ticker "$f"'
t b-cp "cp 5 MiB in and out" \
  'head -c 5242880 /dev/urandom > /tmp/big; kubectl cp /tmp/big app/ticker:/tmp/big && kubectl cp app/ticker:/tmp/big /tmp/back && sha256sum /tmp/big /tmp/back | cut -d" " -f1' \
  '[ $(sort -u "$f" | wc -l) = 1 ]'
(sleep 5; for i in 1 2 3; do k -n app create configmap "w$i" --from-literal=a=b; sleep 1; done) > /dev/null &
t b-watch "get -w sees 3 configmaps made while it watches" \
  'timeout 20 kubectl get configmaps -w --output-watch-events -o name; true' '[ $(grep -c "ADDED.*configmap/w" "$f") = 3 ]'
t b-helm "helm upgrade --install a chart made in the pod, --wait" \
  'cd /tmp && helm create demo > /dev/null && helm upgrade --install demo ./demo --wait --timeout 4m && helm status demo | grep STATUS && helm uninstall demo --wait'
if command -v flux > /dev/null; then
  k -n app apply -f - << 'EOF'
apiVersion: source.toolkit.fluxcd.io/v1
kind: HelmRepository
metadata: {name: podinfo}
spec: {interval: 1h, url: https://stefanprodan.github.io/podinfo}
EOF
  t b-flux "flux reconcile source helm" 'flux reconcile source helm podinfo -n app --timeout 3m'
  t b-flux-get "flux get sources helm" 'flux get sources helm -n app'
fi
pod=proxied-cp
t b-cp-node "from a pod on the control plane (the API server is its host): whoami and exec" \
  'kubectl auth whoami -o jsonpath="{.status.userInfo.username}"; echo; kubectl exec ticker -- echo exec-ok' \
  'grep -q exec-ok "$f"'
pod=proxied

# --- Phase C: timeouts and revocation ----------------------------------------------------------------------------
note "| | **C: idle timeout and revocation** | | | |"
listener "websocket,spdy/3.1" 15s
sleep 10
t c-idle "an idle watch with stream_idle_timeout 15s ends" \
  'start=$(date +%s); timeout 60 kubectl get configmaps -w -o name > /dev/null; echo "exit $? after $(( $(date +%s) - start ))s"' \
  'grep -Eq "exit [0-9]+ after (1[0-9]|2[0-9])s" "$f"'
t c-idle-exec "an idle exec with stream_idle_timeout 15s ends" \
  'start=$(date +%s); timeout 60 kubectl exec ticker -- sleep 40; echo "exit $? after $(( $(date +%s) - start ))s"' \
  'grep -Eq "after (1[0-9]|2[0-9])s" "$f"'
listener "websocket,spdy/3.1" 900s
sleep 10

# A watch running across: the RoleBinding's deletion, then the policy's redirect going, then the listener going.
k -n sessions exec proxied -- bash -c 'nohup kubectl get configmaps -w --output-watch-events -o name > /tmp/rw.log 2>&1 &'
sleep 5
k -n app create configmap r1 --from-literal=a=b
sleep 3
k -n app delete rolebinding session-a
sleep 3
k -n app create configmap r2 --from-literal=a=b
sleep 3
t c-revoked-new "a new request after the RoleBinding is deleted" 'kubectl get pods 2>&1; true' 'grep -q Forbidden "$f"'
t c-revoked-watch "the watch started before still sees a configmap made after" 'cat /tmp/rw.log' 'grep -q configmap/r2 "$f"'
k -n sessions patch cnp proxied --type=json -p '[{"op":"replace","path":"/spec/egress","value":[]}]'
sleep 10
k -n app create configmap r3 --from-literal=a=b
sleep 5
t c-unredirected-watch "after the policy's kube rule is removed, the watch still sees one made after" \
  'cat /tmp/rw.log; pgrep -f "kubectl get configmaps -w" > /dev/null && echo still-running' 'grep -q configmap/r3 "$f"'
t c-unredirected-new "after the policy's kube rule is removed, a new request fails" \
  'timeout 15 kubectl get --raw /version 2>&1; echo exit $?' '! grep -q "^exit 0" "$f"'
k -n sessions delete ciliumenvoyconfig spike-kube
sleep 15
k -n app create configmap r4 --from-literal=a=b
sleep 5
t c-unlistened-watch "after the listener is deleted too, the watch still sees one made after" \
  'cat /tmp/rw.log; pgrep -f "kubectl get configmaps -w" > /dev/null && echo still-running' 'grep -q configmap/r4 "$f"'
k -n sessions exec proxied -- pkill -f "kubectl get configmaps -w"
grant
listener "websocket,spdy/3.1" 900s
k apply -f "$here/policies.yaml"
sleep 10

# --- Phase D: latency ----------------------------------------------------------------------------------------------
note "| | **D: latency (ms; median, p90 of 50)** | | | |"
# curl's time_total for GET /version: each on a new connection, and 50 over one kept-alive connection.
lat() {
  local who=$1 args=$2
  local url="https://\$KUBERNETES_SERVICE_HOST:\$KUBERNETES_SERVICE_PORT/version"
  pod=$who
  t "d-$who-new" "$who: GET /version on a new connection each" \
    "for i in \$(seq 50); do curl -s -o /dev/null -w '%{time_total}\n' $args $url; done | sort -n | awk '{a[NR]=\$1*1000} END {printf \"median %.1f p90 %.1f\n\", a[int(NR/2)], a[int(NR*0.9)]}'"
  t "d-$who-reuse" "$who: GET /version, 50 on one connection" \
    "curl -s -o /dev/null -w '%{time_total}\n' $args \$(for i in \$(seq 50); do echo $url; done) | awk 'NR>1 {print \$1}' | sort -n | awk '{a[NR]=\$1*1000} END {printf \"median %.1f p90 %.1f\n\", a[int(NR/2)], a[int(NR*0.9)]}'"
  t "d-$who-kubectl" "$who: kubectl get pods, 20 runs" \
    "for i in \$(seq 20); do s=\$(date +%s%N); kubectl get pods -n app > /dev/null; echo \$(( (\$(date +%s%N) - s) / 1000000 )); done | sort -n | awk '{a[NR]=\$1} END {printf \"median %d p90 %d\n\", a[int(NR/2)], a[int(NR*0.9)]}'"
}
sa=/var/run/secrets/kubernetes.io/serviceaccount
lat proxied "--cacert $sa/ca.crt"
lat direct "--cacert $sa/ca.crt -H \"Authorization: Bearer \$(cat $sa/token)\""
pod=proxied

# --- Phase E: load on the node's Envoy from long watches -----------------------------------------------------------
note "| | **E: the worker's Envoy under 100 watches** | | | |"
cilium=$(k -n kube-system get pods -l k8s-app=cilium --field-selector spec.nodeName=$name-worker -o name)
envoy_stats() {
  k -n kube-system exec "$cilium" -c cilium-agent -- sh -c '
    for p in /proc/[0-9]*; do
      [ "$(cat $p/comm 2>/dev/null)" = cilium-envoy ] || continue
      rss=$(awk "/VmRSS/ {print \$2}" $p/status)
      ticks=$(awk "{print \$14 + \$15}" $p/stat)
      echo "$rss $ticks"
    done'
}
churn() { for i in $(seq 100); do k -n app create configmap "c$1-$i" --from-literal=a=b > /dev/null; done; }
read -r rss0 ticks0 < <(envoy_stats)
s=$(date +%s); churn base; base_secs=$(($(date +%s) - s))
read -r rss1 ticks1 < <(envoy_stats)
k -n sessions exec proxied -- bash -c 'for i in $(seq 100); do nohup curl -sN --cacert /var/run/secrets/kubernetes.io/serviceaccount/ca.crt "https://$KUBERNETES_SERVICE_HOST:$KUBERNETES_SERVICE_PORT/api/v1/namespaces/app/configmaps?watch=1" > /tmp/watch-$i.log 2>&1 & done'
sleep 10
read -r rss2 ticks2 < <(envoy_stats)
s=$(date +%s); churn watched; watched_secs=$(($(date +%s) - s))
sleep 5
read -r rss3 ticks3 < <(envoy_stats)
t e-watches "100 watches all saw the 100 configmaps made while they ran" \
  'for i in $(seq 100); do grep -c "\"name\":\"cwatched-" /tmp/watch-$i.log; done | sort -u' '[ "$(cat "$f")" = 100 ]'
k -n sessions exec proxied -- pkill curl
note "| | Envoy RSS (KiB): before $rss0, after a churn of 100 configmaps without watches $rss1, with 100 watches open $rss2, after the same churn through them $rss3 | | | |"
note "| | Envoy CPU ticks (1/100 s): churn without watches $((ticks1 - ticks0)) over ${base_secs}s, 100 watches open for 10s $((ticks2 - ticks1)), churn through them $((ticks3 - ticks2)) over ${watched_secs}s | | | |"

log "done"
cat "$results"
[ -n "${GITHUB_STEP_SUMMARY:-}" ] && cat "$results" >> "$GITHUB_STEP_SUMMARY"
exit 0
