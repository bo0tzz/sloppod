# 13. Container workloads run inside or beside the session pod

- Status: Accepted
- Date: 2026-10-26

## Context and Problem Statement

About 2k container commands in past sessions break down as:

- throwaway Postgres instances
- compose dev stacks that bind-mount the source tree being edited
- one-off `docker run`s
- around 100 image builds
- a few kind clusters for developing operators

Very little of this needs a Docker daemon as such. Session pods are unprivileged.

## Decision Outcome

| Use | Approach |
|---|---|
| Throwaway Postgres, one-off images | Plain pods in a per-session namespace (the `namespace` capability), or `podman run` inside the session pod |
| Compose dev stacks | Rootless podman and `podman compose` inside the session pod, so bind-mounts of the working tree keep working |
| Image builds | `podman build`/buildah inside the pod, or a shared rootless buildkitd that sessions reach over mTLS |
| kind | envtest for integration tests; vCluster OSS (namespace-scoped) for e2e |
| Untrusted images | gVisor RuntimeClass |
| Full dockerd or kind as a last resort | Kata (privileged only inside the VM) |

The per-session namespace is created only when a session needs extra workloads. It gets:

- a ResourceQuota and LimitRange
- PodSecurity `baseline`
- a Role with no write access to NetworkPolicy or quota objects
- egress limited to the session

### Consequences

- Good: no privileged pods; the same isolation model applies to everything.
- Bad: depends on Kubernetes user namespaces (`hostUsers: false`). On Talos this needs `user.max_user_namespaces` raised from its hardened default of 0. Rootless podman also needs a Localhost seccomp profile that allows unshare/mount, and `/dev/net/tun` (via a device plugin) for bridge networking.
- Bad: kaniko is archived and sysbox has no Talos extension, so neither is an option.

## More Information

On Talos v1.14 a `hostUsers: false` pod failed with "no space left on device" from unshare, because `user.max_user_namespaces=0`. Raising it is an accepted dependency, not yet applied.

Research: Kubernetes user namespaces are GA since 1.36. Talos ships kernel 6.18, containerd 2.3 and runc 1.5. vCluster OSS v0.37 is Apache-2.0. gVisor and Kata are official Talos extensions.

2026-12-04: none of this is built yet ([#74](https://github.com/bo0tzz/sloppod/issues/74)). The session image has no podman or buildah, and there's no `namespace` capability; image builds are [#37](https://github.com/bo0tzz/sloppod/issues/37). Sessions run tests against services they start themselves as processes, e.g. sloppod's throwaway Postgres.

2026-12-06: reaching what a session serves (a dev server on a port, a built site, a file it made) is [ADR 34](0034-reaching-what-a-session-serves.md): one origin per port under a preview domain, reached through connections the supervisor dials back to the runtime. A workload in the pod, or published to its `localhost` from a podman stack, is reachable that way. A direct route to the per-session namespace's Services waits until that namespace exists.

2026-12-10: the per-session namespace is built on the `kube` grant ([ADR 2](0002-capabilities.md), same date; [#585](https://github.com/bo0tzz/sloppod/issues/585)).
The `namespace` capability makes the namespace with the quota, LimitRange, PodSecurity and egress above, then grants the session a level there whose ClusterRole leaves out NetworkPolicy writes.
`edit` already leaves out quota and LimitRange writes.
The session reaches the API server for it through its kube listener ([ADR 11](0011-enforcement-at-the-pod-boundary.md)), like any other `kube` grant.

2026-12-22: how the `namespace` capability is built (the 2026-12-10 note above, and [ADR 2](0002-capabilities.md)'s of the same date), settling what neither says. bo0tzz asked for it before image builds ([#37](https://github.com/bo0tzz/sloppod/issues/37)), and for the namespace's total resources to be part of the grant (2026-12-21).

- **The grant carries the quota.** `namespace` is a built-in with params `{quota: {cpu, memory, storage, pods}}`, each a Kubernetes quantity (`pods` a count).
  The quota becomes the namespace's ResourceQuota: `requests.cpu` and `limits.cpu` are `cpu`, `requests.memory` and `limits.memory` are `memory`, `requests.storage` (what its volume claims ask for) and `limits.ephemeral-storage` (what its containers write to their own disks) are each `storage`, and `pods` is `pods`.
  Chart values give the quota a grant gets when it names none (`namespace.quota.default`) and the most it may ask for of each (`namespace.quota.max`); a request above the maximum is refused, naming it.
  The approval shows the amounts, and the grants list shows them while it's live.
  A grant within the default quota may be covered by a standing approval or `auto`, as ADR 2's note allows for writes in the session's own namespace; one above it is approved one at a time, so a person sees every amount past what the operator chose as ordinary.
- **A LimitRange gives every container defaults** (`namespace.limitRange`: a default request and limit of CPU, memory and ephemeral storage), so a pod that sets none (one that meets PodSecurity `restricted` below, such as Postgres run as its own user with the securityContext it asks for) isn't refused by the quota for lacking them.
  A pod that sets its own is held to the quota as it is.
- **More or less through a proposal, in place.** The session asks with `request_grant` (`namespace`, `{quota}`) while it holds one, and that's a raise of the grant it holds, as a `branch` grant is raised to force-push (ADR 2, 2026-12-09) or a `work` grant to a higher level: the same row, approved like a new grant, with its new quota shown beside the one it has.
  Lowering counts the same, so a session that's done with a big database can give the room back.
  Approving it patches the ResourceQuota, and nothing else changes: the namespace, its workloads, the session's binding and its kube listener stay as they are.
  A binding is recorded with `params_hash`, which hashes only what it binds (`level`, `cluster_role`, `rules_hash`, `namespaces`, `cluster`, `rules`), not the rest of the grant's params, so a new quota leaves it the same binding.
  A quota lowered below what's in use stops new pods and claims until enough are gone; Kubernetes doesn't evict what runs.
  The owner can do the same from the grants list, granting `namespace` again with another quota.
- **One namespace per session, named by its whole id**: `sloppod-s-<session id>` (46 characters), not ADR 2's `sloppod-s-<id8>`.
  Session ids are UUIDv7, whose first 8 hex digits are their creation time in units of about 65 seconds, so two sessions started a minute apart would share one.
  A session holds at most one `namespace` grant; a sub-session never inherits it and asks for its own, as with `kube`.
- **It lives as long as the grant, and parking keeps it.** It's made when the grant is, and deleted when the grant ends: revoked, run out, or with the session when it's purged.
  Deleting a session keeps it, as it keeps the session's volume, until the purge a week later ([ADR 25](0025-session-lifecycle.md)), so a session restored meanwhile has its workloads back with its work.
  Parking keeps it and what runs there, so a database the session filled is still there when it wakes; its pods keep their share of the cluster meanwhile, held to the quota.
  Archiving deletes it, as it deletes the session's volume ([ADR 25](0025-session-lifecycle.md)): the grant stays, and resuming the session makes a new, empty namespace, as it makes a new workspace.
  The runtime makes and deletes it while reconciling the session's Kubernetes access (ADR 11's 2026-12-10 note), under the session's egress lock: its binding's record is what says the namespace exists, so a deletion that fails is tried again, after a restart too, until the API server says it's gone.
- **Its level isn't tied to the rules approved.** The level is the chart's `<release>-namespace` ClusterRole: the chart's `write` rules for Kubernetes' built-in API groups, without NetworkPolicy or Ingress writes (it still reads them), with no aggregation.
  Nothing it makes there should reach past the namespace through a controller, which its network policy can't see: an Ingress, or a Service of type `LoadBalancer` or `NodePort` or with `externalIPs`, asks an ingress or load-balancer controller for outside exposure.
  So Ingress writes are left out, and a ValidatingAdmissionPolicy on requests from sessions' ServiceAccounts (`sloppod-session-*` in sloppod's namespace) in `sloppod-s-*` namespaces refuses a Service that isn't a plain `ClusterIP` one (headless included) without `externalIPs`.
  What else it can make stays inside the namespace: pods, claims (bounded by the quota's storage), Services, ConfigMaps, Secrets, Jobs and the like.
  It's bound, by a RoleBinding in the namespace, to the session's ServiceAccount, and the authorizer judges requests against it as for any `kube` grant.
  Unlike a `kube` grant, a `namespace` grant doesn't record its level's rules and isn't revoked when they change.
  What that tie guards against is a grant approved as a read starting to write; this grant writes everything its level allows from the start, in a namespace that holds only the session's own workloads.
  Tied, every session's namespace and its data would be deleted whenever a release changed the role.
  The fence that matters (no NetworkPolicy, quota or LimitRange writes) is the chart's role, which the operator sets, as they set every level.
- **Its network policy is the enforcer's**, a CiliumNetworkPolicy in the namespace that the session can't write (its level has no rights to `cilium.io`):
  - ingress only from its own pods and the session's pod;
  - egress only to its own pods, and DNS for names under the cluster domain, which cluster DNS answers itself, as the session's own DNS rules allow.

  So a pod there reaches less than the session: nothing outside the namespace, no API server, no runtime, no listener.
  Its images are pulled by the kubelet, not the pod, so pulling isn't egress.
  What a builder there needs to reach (registries, through the session's listener and grants) comes with image builds ([#37](https://github.com/bo0tzz/sloppod/issues/37)).
  The session's own policy adds egress to the namespace's pods on any port, so it reaches them by their Services' names (`NO_PROXY` covers the cluster domain already).
- **PodSecurity `restricted`**, enforced and warned through the namespace's labels, rather than the `baseline` above (bo0tzz, 2026-12-22): the session's own pod already runs that way, and the pods it starts shouldn't run weaker. Its pods run as non-root with seccomp `RuntimeDefault`, all capabilities dropped and no privilege escalation, so a plain `kubectl run`, or an image that must start as root, is refused, and the session writes the securityContext. Admission only refuses: nothing fills that in.
- **Containing the runtime.** Making namespaces is cluster-wide, so the chart gives the runtime `create`, `get`, `patch` and `delete` on `namespaces`, writes to `resourcequotas`, `limitranges`, `ciliumnetworkpolicies` and `rolebindings` in any namespace, and `bind` on the namespace level's ClusterRole.
  A ValidatingAdmissionPolicy on the runtime's ServiceAccount narrows that to what this needs: namespaces named `sloppod-s-*` carrying the label `sloppod.dev/session`; quotas, LimitRanges and policies only in such namespaces; and a RoleBinding of the namespace level only there, to a session's ServiceAccount, as the existing policy holds the other levels.
- **Off by default** (`namespace.enabled`), since it widens the runtime's RBAC to the whole cluster, which the operator turns on knowingly; `docs/deploy.md` says what it grants.
  It needs nothing of `kube.*`: a deployment can offer per-session namespaces without offering the cluster's other namespaces.
- **The session sees it** in `~/.kube/config`, whose namespace is its own namespace's when it holds one, and in its grants: the grant's description names the namespace and its quota.

2026-12-22: the `namespace` capability is built as the note above says (`crates/base/src/namespaces.rs`; the chart's `namespace.*` values, off by default; `docs/deploy.md`, "Namespaces of sessions' own"). `dev/e2e.sh` covers a plain `kubectl run` refused by PodSecurity `restricted`, a session running Postgres there as its own user and reaching it by its Service's name, the quota refusing a pod past it and an approved request raising it in place, the writes it may not make (a quota, a NetworkPolicy, a `LoadBalancer` or `NodePort` Service), a pod there reaching only its namespace, parking keeping it, and revoking the grant deleting it. Another admission policy refuses a pod there whose probe or lifecycle hook names a `host`: the kubelet sends those from the node, past the namespace's network policy. Archiving starts deleting the namespace as one of its steps, so a wake right after it makes a new one rather than keeping the old. One difference from the note: the admission policy on Services holds every writer in a `sloppod-s-*` namespace, not only the sessions' ServiceAccounts, since nothing else should make a Service there. With namespaces offered, a `kube` grant never names a `sloppod-s-*` namespace, even one listed or selected, and the admission policy on the runtime's bindings holds its deletions too.
