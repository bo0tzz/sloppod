# The Kubernetes API through a session's egress listener (2026-12-10)

Can a session reach the API server through a listener of its own (ADR 11), with the token attached there instead of mounted in the pod?
The kube grant (#585) needs an answer before it's built.
#585 proposed mounting a token in the pod, because it expected the proxy to struggle with `exec`, `attach`, `port-forward` and long watches.
The owner accepts a token in the pod only if proxying is much harder.
Work item: "Kube grant design: spike the API server through the egress listener, then an ADR amendment as a docs-only PR".

**Answer: proxying works, and needs no unreasonable changes.**
Everything kubectl, helm and flux did went through the listener.
That includes `exec` (with `-i` and `-it`), `attach`, `port-forward`, `cp`, `logs -f`, `get -w`, `helm upgrade --install --wait` and `flux reconcile`.
The listener needed one change beyond what sloppod writes today: `upgrade_configs` for `websocket` and `spdy/3.1`.
It also needs an upstream cluster of its own, checked against the cluster's CA, and a longer idle timeout.
Latency on a kept-alive connection was 0.5 ms through the listener against 0.4 ms direct.
100 open watches added under 7 MiB to the node's Envoy.

## How it ran

A session pod can't run kind, so the spike ran in CI, on draft [#795](https://github.com/bo0tzz/sloppod/pull/795).
Its script is `dev/spikes/kube-api/run.sh` on the branch `sloppod/e1f4b01a-kube-spike`, and its results are in [run 48488277314](https://github.com/bo0tzz/sloppod/actions/runs/48488277314).

- **Cluster:** a two-node kind cluster (Kubernetes 1.37, kubectl 1.37.1).
  It ran Cilium 1.20.4 with the dev cluster's values (`dev/cilium-values.yaml`: kube-proxy replacement, socket LB, Envoy embedded in the agent).
- **Session pods:** `proxied` on the worker, so the API server is a remote node to it.
  `proxied-cp` on the control-plane node, where the API server is the host.
  Both have `automountServiceAccountToken: false`.
  Instead, a ConfigMap is mounted at the in-cluster path, with the listener CA's certificate as `ca.crt`, `placeholder-the-listener-replaces` as `token`, and `app` as `namespace`.
- **Policy:** a CiliumNetworkPolicy redirects `toEntities: [kube-apiserver]` on ports 443 and 6443 to a CiliumEnvoyConfig listener.
  Nothing else is allowed.
- **Listener:** shaped like a session's (`crates/enforcer`).
  It terminates TLS with a certificate from the spike's CA, for the `kubernetes` Service's ClusterIP and names.
  Its connection manager has `normalize_path`, `merge_slashes`, `request_timeout: 0s` and a route `timeout: 0s`.
  It replaces `Authorization` with a TokenRequest token for the ServiceAccount `session-a`, which has `admin` in `app` and nothing else.
  In sloppod the authorizer would attach that token through `ext_authz`.
  ADR 11's first spike showed `ext_authz` attaching a header, so the spike used a static header to keep the runtime out.
  Upstream, an `ORIGINAL_DST` cluster re-originates TLS to wherever the connection was headed (the node's `6443`, after socket LB), with SNI `kubernetes.default.svc`, checked against the cluster's CA.
- **Baseline:** a third pod, `direct`, has a mounted token, and a policy allows it to reach `kube-apiserver` without the listener.

## Results

| What | Result |
|---|---|
| `kubectl auth whoami` | `system:serviceaccount:sessions:session-a`: the listener's token, not the placeholder |
| `get pods -n app`; `get pods -n kube-system` | listed; `Forbidden` (RBAC applies) |
| A connection to the node's own address (`172.18.0.3:6443`) instead of the ClusterIP | served by the listener too (its certificate, `200`): there's no way around it by address |
| `logs -f` for 20 s | streamed every line |
| From the control-plane node's pod (API server on its host): `whoami` and `exec` | both worked |
| **Without `upgrade_configs`** (the listener as sloppod writes it today) | |
| WebSocket handshake for `exec` | `403` from Envoy itself |
| `exec`, `port-forward` | failed: kubectl falls back from WebSocket to SPDY, and Envoy refuses that upgrade too (`unable to upgrade connection: empty server response`) |
| **With `upgrade_configs: websocket` only** | |
| WebSocket handshake by hand | `101`, `sec-websocket-protocol: v5.channel.k8s.io` |
| `exec`, `exec -i` with 1 MiB both ways, `exec -it` under a pty, `attach`, `port-forward`, `cp` of 5 MiB both ways | all worked, over WebSocket (no fallback possible) |
| `exec` and `port-forward` with SPDY forced | failed, as expected |
| **With `websocket` and `spdy/3.1`** | |
| `exec` and `port-forward` with SPDY forced | worked |
| `get -w` | saw the three ConfigMaps made while it watched |
| `helm create` then `helm upgrade --install --wait`, `helm uninstall --wait` | deployed, waited for ready, uninstalled |
| `flux reconcile source helm`, `flux get sources helm` | reconciled; listed |

kubectl 1.37 tries WebSocket first and falls back to SPDY when the upgrade fails.
So `websocket` alone carries kubectl.
`spdy/3.1` is still worth allowing, for older clients and tools that only speak SPDY.

### Timeouts

- With `stream_idle_timeout: 15s`, an idle `kubectl get -w` (no events) was ended after 16 s, and **kubectl exited 0 without a word**.
  Reflectors (helm's `--wait`, controllers) watch again after that, but a person or agent watching with `get -w` just sees it stop.
  At today's 900 s, an idle watch ends after 15 minutes.
  The API server ends watches itself after 30 to 60 minutes (`--min-request-timeout`, 1800 s by default, randomised up to twice that).
  The kube listener should therefore outlast that, so the API server is what ends a watch, as it would for a client talking to it directly.
- An idle `exec` (`sleep 40`) under the same 15 s timeout ran to the end: client-go pings its streams, so an open `exec` isn't idle to Envoy.

### Revocation

A watch was started, and then, one step at a time:

| Step | New requests | The watch already open |
|---|---|---|
| The RoleBinding deleted | `Forbidden` at once | still saw a ConfigMap made after |
| The policy's redirect replaced by sloppod's release fence (default deny plus `egressDeny` of everything), and new TCP connections to the API server checked to fail | fail to connect | still saw a ConfigMap made after |
| The listener's CiliumEnvoyConfig deleted | | saw nothing more; kubectl kept running and didn't notice |

So neither RBAC nor the network policy ends a stream that has already started.
A token in the pod would behave the same: the API server authorizes a request once, when it starts.
The proxy can do better: deleting the listener stops what's open.
The client then hangs until its own timeout, rather than failing.

### Latency

`GET /version` with curl, 50 samples each, every sample checked to be a `200`.
The kept-alive run was also checked to use a single connection.

| | through the listener | direct, token in the pod |
|---|---|---|
| a new connection each time | median 4.8 ms, p90 5.2 | median 5.6 ms, p90 6.1 |
| one kept-alive connection | median 0.5 ms, p90 0.6 | median 0.4 ms, p90 0.4 |

On a kept-alive connection the listener adds about 0.1 ms.
New connections were slightly faster through it: the pod's TLS handshake is with Envoy on its own node, and Envoy reuses its upstream connections.
In sloppod, each request would also pay the authorizer's round trip, as every intercepted request already does.
A watch, `exec` or `port-forward` pays it once, when it starts.

The `kubectl get` timings weren't measured.
The loop passed `--request-timeout`, and with that flag kubectl 1.37 ignored the in-cluster config and went to `localhost:8080`, in both pods alike.
That's a reason to give sessions a kubeconfig file rather than in-cluster files.

### Load on the node's Envoy

The worker's `cilium-envoy`, with 100 watches open through the listener, while 100 ConfigMaps were made in 5 s:

| | RSS | CPU |
|---|---|---|
| no watches | 55.2 MiB | 0.01 s for the 100 ConfigMaps |
| 100 watches open, idle for 10 s | 61.8 MiB | 0.21 s while they opened |
| the same 100 ConfigMaps through them (10 000 events) | 62.0 MiB | 0.51 s |

About 68 KiB per open watch, and about 50 µs of Envoy CPU per event delivered.
A session holds a handful of watches at most, so this doesn't limit how many sessions a node runs.

## What it settles, and what it doesn't

- **Proxied rather than a token in the pod.**
  ADR 11 holds: no credential in the pod, every request seen by the authorizer, and a stream that revocation can stop.
  Remote clusters, #585's later step, then work the same way, with a different upstream.
  The changes are small, all in the listener: `upgrade_configs`, an upstream cluster with the cluster's CA, a longer idle timeout, and no request-body buffering.
- **Not tried:**
  - `ext_authz` in front of an upgrade request (the spike attached the token with a static header);
  - a kubeconfig file instead of in-cluster files (the same traffic, to the API server's name rather than its ClusterIP);
  - an API server outside the cluster;
  - a cluster where the API server isn't on the nodes (managed control planes, where `kube-apiserver` is an external address that Cilium labels).
  The build's first end-to-end step covers the first two.
