# sloppod

A runtime for coding-agent sessions. Sessions run in sandbox pods on Kubernetes, are not tied to any directory, and get access to things through composable, requestable capabilities. Outward-facing actions go through human review unless a standing approval covers them.

## Docs

- [How we work on sloppod](docs/practice.md)
- [MVP: dogfooding](docs/mvp.md), the first milestone (done)
- [Deploying](docs/deploy.md)
- [Runtime API](docs/api.md)
- [Wait checks](docs/wait-checks.md): building a module a session waits on

### Architecture decisions

ADR numbers are permanent. This index groups them by topic, concepts first. An ADR records a decision: `Accepted` once it is agreed, whether or not it is built yet. What is built of it, and what isn't, is in its dated notes under More Information.

Concepts:

- [1. Sessions are decoupled from directories and owned by the runtime](docs/adr/0001-sessions-decoupled-from-directories.md)
- [2. Capabilities are composable, requestable grants](docs/adr/0002-capabilities.md)
- [3. Outward actions are proposals executed by the runtime](docs/adr/0003-proposals-and-trusted-executor.md)
- [4. Interaction is asynchronous](docs/adr/0004-asynchronous-interaction.md)
- [5. Sessions can be parked and woken](docs/adr/0005-park-and-wake.md)
- [25. Sessions move through their lifecycle by themselves](docs/adr/0025-session-lifecycle.md)
- [35. Sessions say what they're working on, and how far along they are](docs/adr/0035-session-status.md)
- [27. Sessions fan out work to sub-sessions](docs/adr/0027-sub-sessions.md)
- [33. Sessions hear about overlapping work through a board per repository](docs/adr/0033-coordination-board.md)
- [30. Work is tracked in sloppod as a graph of items](docs/adr/0030-work-items.md)
- [31. Sessions are organised by tags](docs/adr/0031-tags.md)
- [32. Autopilot fills an account's windows with work from the graph](docs/adr/0032-graph-autopilot.md)
- [37. A work item's cost is estimated from similar finished work, by the graph and by a model](docs/adr/0037-cost-estimates.md)
- [6. The runtime is self-referential](docs/adr/0006-self-reference.md)
- [7. Extension points have plugin-shaped boundaries](docs/adr/0007-extension-points.md)
- [40. Repositories can be on any forge, and their names say which](docs/adr/0040-forges.md)
- [23. Users and ownership](docs/adr/0023-users-and-ownership.md)
- [28. Sessions act as their owner only through grants the owner controls](docs/adr/0028-acting-as-the-owner.md)
- [29. Every grant names the credential it acts with](docs/adr/0029-grants-name-their-credential.md)

Approach:

- [8. Memory is a shared service](docs/adr/0008-shared-memory-service.md)
- [9. Agents are integrated through ACP](docs/adr/0009-acp.md)
- [10. Sessions always run in sandbox pods](docs/adr/0010-sessions-run-in-pods.md)
- [11. Enforcement happens at the pod boundary](docs/adr/0011-enforcement-at-the-pod-boundary.md)
- [12. Tools come from mise via a trusted installer](docs/adr/0012-tooling-via-mise.md)
- [13. Container workloads run inside or beside the session pod](docs/adr/0013-container-workloads.md)
- [39. Session pods start small and grow their memory in place, moving when their node is full](docs/adr/0039-session-memory-grows-in-place.md)
- [34. The user reaches what a session serves through a preview origin](docs/adr/0034-reaching-what-a-session-serves.md)
- [19. Repositories come from runtime-managed mirrors](docs/adr/0019-repositories-from-runtime-mirrors.md)
- [20. Inference accounts can be switched under a running session](docs/adr/0020-switchable-inference-accounts.md)
- [21. Credentials live in the runtime](docs/adr/0021-credentials-live-in-the-runtime.md)
- [36. Secrets a session needs are sealed outside the pod, in the browser where it can](docs/adr/0036-secrets-sealed-outside-the-pod.md)
- [22. memini keys per session](docs/adr/0022-memini-keys-per-session.md)
- [24. Proposals are reviewed by another model before a human sees them](docs/adr/0024-automated-review-before-human-review.md)
- [26. The runtime makes small model calls of its own](docs/adr/0026-runtime-inference.md)

Implementation:

- [14. The runtime is written in Rust](docs/adr/0014-rust.md)
- [15. Postgres is the source of truth](docs/adr/0015-postgres.md)
- [16. Session pods are agent-sandbox Sandboxes](docs/adr/0016-agent-sandbox.md)
- [17. An in-pod supervisor bridges the agent to the runtime](docs/adr/0017-in-pod-supervisor.md)
- [18. The UI is Svelte with @immich/ui](docs/adr/0018-ui.md)
- [38. The runtime runs as several replicas that share the sessions](docs/adr/0038-several-runtime-replicas.md)

## License

[AGPL-3.0](LICENSE)
