# 15. Postgres is the source of truth

- Status: Accepted
- Date: 2026-10-26

## Context and Problem Statement

Somewhere needs to hold sessions, event logs, transcript blobs, capability definitions, grants, proposals, approvals, standing approvals and runtime config.

## Considered Options

- Postgres
- CRDs in etcd, reconciled by a controller
- SQLite on a PVC

## Decision Outcome

Chosen option: **Postgres**, run with CloudNativePG. It could share a cluster with memini ([ADR 8](0008-shared-memory-service.md)).

Kubernetes objects are *derived*: Sandboxes and pods, CiliumNetworkPolicies, Secrets, bound tokens and namespaces. They carry labels with the session and grant IDs, and owner references where possible so they are garbage-collected, and the runtime reconciles them against the database.

### Consequences

- Good: one transactional store for everything, including large transcripts and event logs. Config edits and history are just rows.
- Bad: state isn't visible through `kubectl`. Drift between the database and the cluster has to be reconciled by the runtime.

## More Information

2026-12-08: the runtime reconciles continuously ([#71](https://github.com/bo0tzz/sloppod/issues/71)), not only at startup. Every 5 minutes it compares what the placement backend runs (`PlacementBackend::running`) and which egress the enforcer has in force (`Enforcer::in_force`, ADR 7) with the database: an active session whose pod or egress is missing gets it back (its pod placed again as at startup, or its egress applied again), and a parked or stopped one whose pod runs again is suspended and fenced in, and has egress it was released of removed once its pod is gone. Each session is decided again and set right under its transition lock, so nothing it does lands beside a park or a wake. A session starting, or one whose copied workspace is being removed, isn't placed again, as at startup. Objects of sessions the database doesn't know are still only logged, by the hourly sweep ([ADR 25](0025-session-lifecycle.md), 2026-11-06): against an empty or restored database every session would look unknown. Owner references are set where an owner exists and its deletion can take the child with it safely: a session's listener (CiliumEnvoyConfig) is owned by its CiliumNetworkPolicy, and the Sandbox already owns its pod and volume claim. The policy isn't owned by the Sandbox: it's the pod's fence, which has to outlast the pod, and the garbage collector would delete it alongside a pod that's still terminating. Memini keys and the runtime's per-session secrets live in the database and memini, not the cluster; they follow the session's placement and release, as before.

2026-12-14: Postgres also holds who owns what across the runtime's replicas ([ADR 38](0038-several-runtime-replicas.md)): the replicas and their heartbeats, session leases, job leases and row claims, and it carries the pushes between replicas (`LISTEN/NOTIFY`). The chart runs two replicas by default and rolls them, so the old and the new release run against one schema during a deploy: migrations are expand, then contract (`AGENTS.md`), and the migrator skips migrations it doesn't know (`ignore_missing`), so an older replica still starts on a newer schema. Each replica opens its own connections, so `max_connections` needs room for each (docs/deploy.md).
