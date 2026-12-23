# 39. Session pods start small and grow their memory in place, moving when their node is full

- Status: Accepted
- Date: 2026-12-22

## Context and Problem Statement

Every session pod asks for the same memory, with request == limit == `session.memory` (`SLOPPOD_SESSION_MEMORY`, 4Gi by default; `crates/observe/src/config.rs`, set in `lifecycle::place`). That 4Gi is sized for the largest thing a session does, a clean build of sloppod, and most sessions never come near it.

Measured on 2026-12-22, over the 7 days before, across 283 session pods (cAdvisor and kube-state-metrics):

- Pods used about 9% of their 4Gi on average, weighted by time.
- The median pod's peak working set was 245 MiB; the 90th percentile 2.8 GiB; the largest 3.9 GiB.
- 12% of pod-time was above 1 GiB, 4.5% above 2 GiB, 0.4% above 3 GiB.
- No session pod was OOM-killed.
- The cluster hit its memory-request ceiling: nodes were 87–96% requested, with 10 session pods requesting 40 GiB while their working sets added up to about 11 GiB and their RSS to about 4.5 GiB. Pods that couldn't be placed waited, and quiet sessions were parked to make room for them ([#454](https://github.com/bo0tzz/sloppod/issues/454), `crates/lifecycle/src/room.rs`).

What a build needs, measured on 2026-12-21 in a fresh session pod (4Gi, 8 CPUs, sloppod at `576dfbf`, the full `mise run check`, the pod's cgroup sampled every 0.25 s, so the agent's own ~0.25 GiB is included):

| run | jobs | peak anon | largest rustc RSS |
|---|---|---|---|
| clean | 4 | 3.21 GiB | 1.84 GiB |
| incremental, a low crate touched | 4 | 1.46 GiB | 1.18 GiB |
| incremental, the runtime touched | 4 | 1.16 GiB | 1.16 GiB |
| clean | 2 | 2.53 GiB | 1.92 GiB |

`memory.current` reached the 4Gi limit in every run after the first: that's page cache (`target/` is 7.8 GiB), which the kernel reclaims at the limit, and what `memory.events`'s `max` counted (+75 to +255 a run). No run hit `oom` or `oom_kill`.

So a session needs about 0.25 GiB most of the time, 1–1.5 GiB for an incremental build, and up to about 3.2 GiB for a clean one. Reserving the peak for the whole life of every pod wastes most of the cluster's memory.

The owner (bo0tzz) chose resizing on demand on 2026-12-22 (work item 01a2553e, session b87a5f3a), with two constraints of their own:

- **No OOM kills.** Memory request stays equal to its limit, and growth raises both. A small request under a fixed 4Gi limit was turned down: it still lets the kernel OOM-kill a pod whose node runs short, and lets the kubelet evict it under node pressure, first among pods using more than they asked for.
- **When the node can't fit the growth, the agent is offered a move,** as it already is for a new session image: the pod is replaced at the larger size, and the scheduler places it where there's room.

Kubernetes is 1.37 here, where in-place pod resize is generally available.

## Considered Options

These were the options put to the owner (work item 01a24bd7):

1. **Burstable pods:** a request of about 2Gi under a limit of about 8Gi.
2. **A memory size per repository**, chosen when the pod is placed.
3. **Resize on demand:** start small, grow in place when the session needs it, shrink when it's idle.
4. **Keep 4Gi for everyone**, since builds fit in it.

## Decision Outcome

**Chosen: option 3.** Session pods start at a floor and grow in place ahead of need, with request == limit throughout. A pod whose node can't fit the growth is moved, at a quiet moment the agent can bring about. Option 1 breaks the no-OOM constraint. Option 2 still reserves the peak all the time, for every session on a repository that sometimes builds. Option 4 is what fills the cluster today.

### Sizes

| setting | value | why |
|---|---|---|
| floor | 1Gi | The agent alone is about 0.25 GiB, so an idle session has 0.75 GiB of headroom, and a step or two covers an incremental build. Below 1Gi, a session that does anything grows at once. |
| step | 1Gi | Four sizes from floor to cap. A smaller step means more resizes on the way up a build, each one a chance for use to outrun the loop. |
| grow at | 70% of the limit | Grows ahead of need: 0.3 GiB of headroom at 1Gi, 0.6 GiB at 2Gi, 0.9 GiB at 3Gi. |
| cap | 4Gi | Today's size: everything that fits today still fits. A clean sloppod build (3.21 GiB anon at 4 jobs) ends at 4Gi with 0.8 GiB to spare. |

The sizes are runtime settings, with these defaults. The utility session ([ADR 26](0026-runtime-inference.md)) keeps its fixed `session.utilityMemory` and doesn't resize: it only runs one-shot judgements.

Checked against the measurements: an incremental build of sloppod (1.16–1.48 GiB anon) takes a pod to 2Gi, and to 3Gi when it crosses 1.4 GiB; a clean build takes it to the cap. The median session (a 245 MiB peak working set, page cache included) never leaves the floor. How much room this frees depends on how long sessions stay above 0.7 GiB of anon memory, which the cAdvisor figures above don't say, since they count page cache. The measurement a week after deploy (work item 01a29cff-ff0c) answers it.

**Cargo's jobs follow the cap, not the size.** `CARGO_BUILD_JOBS` is set once, in the pod's environment, from its memory (one job per GiB, at least 2). A pod placed at 1Gi would build with 2 jobs for its whole life, however far it grows. The runtime sets it from the cap instead: 4 jobs, as today, and what the clean-build figure above was measured with.

### What the supervisor measures

The supervisor ([ADR 17](0017-in-pod-supervisor.md)) reads its own container's cgroup v2 files every second:

- `memory.max`: the limit as it is now. The supervisor sees a resize take effect without being told.
- `memory.current`: all of it, page cache included.
- `memory.stat`: `anon`, `file`, `shmem` and `kernel`.
- `memory.pressure` (PSI): `some` and `full` `avg10`. Skipped where the kernel has no PSI.
- `memory.events`: `max`, `oom` and `oom_kill`, as counts.

**Use is what the kernel can't reclaim: `memory.current − file + shmem`.** Page cache is left out, since the kernel drops it before it OOM-kills anything; counting it would grow every pod to the cap after its first build. `shmem` is file pages that can't be dropped (tmpfs), so it's counted back in. The `max` events aren't a signal either: they are the kernel reclaiming page cache at the limit, which happens on every build. What else says a pod needs more:

- PSI `some avg10` above 10%: the pod is stalling on reclaim. Its page cache is too small for its work, and builds slow down. This grows the pod by a step even under 70% use.
- An `oom` or `oom_kill` event: the loop was too slow. Recorded as an event and a metric; the kubelet's own report of the restart is told to the agent, as today (docs/deploy.md).

**It reports over the supervisor link** ([ADR 17](0017-in-pod-supervisor.md)), as a `Memory` message beside `Disk`, not over a new endpoint. The link already goes to the replica that owns the session ([ADR 38](0038-several-runtime-replicas.md)), which is the one that resizes it. The supervisor sends a reading when it changes: use by 64 MiB or more since the last one sent, use crossing the grow threshold of the limit it has now, PSI crossing its threshold, or a new `oom` event. It also sends one at least every 30 s, for metrics and for shrinking. The runtime gives the supervisor both thresholds on every link (`Launch` and `Attach`), so a crossing is reported at once, even when it's less than 64 MiB. The runtime decides; the supervisor only reports.

Both ends agree on every link: the supervisor says in its `Hello` that it sends `Memory`, and only a runtime that resizes answers with the thresholds. A supervisor that doesn't say it, or isn't given the thresholds, keeps its pod at the size it has. That covers a rollback to a runtime from before this ADR. It drops `Memory` frames, so a running pod can no longer grow. But the rollback also brings back the earlier session image (unless `session.image.tag` is pinned; then park the live sessions instead), and that runtime replaces each pod running another image at its next quiet moment (`roll_images`). It replaces the pod at the fixed `session.memory` that release places pods with, which is the cap. Until then, a pod that needs more than it has is told so, by the OOM notice at worst. docs/deploy.md's "Rolling back" says this.

Scraped metrics (cAdvisor, every 30 s or more) are too slow to grow ahead of a build.

### How a pod is resized

**The runtime patches the pod's `resize` subresource**, raising request and limit together. It doesn't patch the Sandbox ([ADR 16](0016-agent-sandbox.md)): its controller (agent-sandbox v1.0.14) patches only a running pod's metadata, never its resources, so a Sandbox's template says what its next pod starts with, not what the current one has.

- **RBAC:** `patch` on `pods/resize` in the runtime's Role, beside what it has on `pods`.
- **The container's `resizePolicy`** says `memory: NotRequired` (the default), so the agent and its commands carry on through a resize.
- **QoS class can't change in a resize.** Session pods today are Burstable, not Guaranteed: they ask for CPU (`session.cpu`, unset by default) without a CPU limit. That doesn't matter here. The constraint is memory request == limit, which keeps a pod from being OOM-killed by its node or evicted before pods over their request, and resizing request and limit together keeps it.
- **Growing:** when a reading puts use above 70% of the limit, the runtime asks for the next size that puts use back under 70%, up to the cap. While a resize is outstanding (`spec` and `status.containerStatuses[].resources` differ, or a resize condition stands), nothing more is asked, as with volume growth (ADR 25, 2026-11-08).
- **What the kubelet says:**
  - Done: `status.containerStatuses[].resources` shows the new size, and the supervisor's next reading shows the new `memory.max`.
  - `PodResizeInProgress`: accepted and being applied. Usually brief. With `reason: Error`, applying it failed; the kubelet retries, and the runtime records it.
  - `PodResizePending` with `reason: Deferred`: the node has no room now. The kubelet retries by itself, for example when another pod on the node ends.
  - `PodResizePending` with `reason: Infeasible`: the node can never fit it.
  - Refused at admission because the size is above the node's allocatable memory (403, "node didn't have enough allocatable resources"): the pod spec is unchanged and no condition is set. Treated as Infeasible. Any other refusal (RBAC, an admission policy) is a configuration error: it's logged and recorded as an event and a metric, and it isn't a reason to move.
- **Shrinking:** only when the session is idle (no turn, nothing queued, none of the agent's commands running) for 10 minutes, to the smallest step that puts use under 50%, never below the floor. The kubelet's decrease is best-effort: it refuses one below the container's current usage, which it reads as all of `memory.current`, page cache included (`validateMemoryResizeAction` in the kubelet), and leaves the resize in progress until usage drops. After a build, page cache keeps `memory.current` near the limit, and the pod can't drop it itself: writing `memory.reclaim` needs a writable cgroup, which the container doesn't have. So the runtime only asks for a decrease when `memory.current` is already 256 MiB under the target. In practice a pod that built stays at its size until it's parked, moved or replaced for an image, and starts at the floor again (below). Shrinking in place is for a pod that grew without building up page cache.

Resizes and their outcomes (done, Deferred, Infeasible, refused, an error), moves, and `oom_kill`s are recorded as session events and as metrics. Session pods' requested and used memory is what the measurement a week after deploy compares.

### When the node can't fit it

A Deferred or Infeasible resize means the session has to move to a node with room, or wait for room on its own.

1. **Quiet sessions on the same node are parked to make room**, by the room check (`room::check`), under the rules it has: quiet for 5 minutes, kept reviewers first, then the longest quiet. Parking one ends its pod, and the kubelet retries the Deferred resize. It's the cheapest way through: nothing moves. Today's check parks one session per waiting pod; it counts the memory to free instead, now that sessions differ in size. For a Deferred resize it counts only sessions on the same node, which the runtime's watch on session pods knows (`spec.nodeName`). For an Infeasible one it parks none.
2. **At the same time, the agent is told,** and offered a move: its pod is replaced at the larger size, through the path image rolls take (`roll_images` with `Hub::replace_pod` and `PlacementBackend::replace_pod`). The runtime writes the larger size into the Sandbox's template (`place`) and deletes the pod gracefully. The supervisor syncs and reports on its way out, the Sandbox's controller starts a new pod from the template, the scheduler places it where there's room, and the agent resumes its conversation there. The move waits for the session to be quiet and settled, as restarting an agent does (`Hub::when_quiet` with `settled`, not `Hub::replace_pod`'s unsettled form): idle, nothing queued, and the supervisor's report on commands must say none run, from after the last turn ended. A session whose count isn't known yet keeps the move pending. So the agent chooses when: it stops what it runs in the background and ends its turn. A running build is never cut off by a move. The notice says what a move costs: its commands end, and the new pod starts with no page cache, so the next build starts cold. Once the moved pod runs, its owner writes the floor back into the template, as any later placement would. The running pod keeps its size, since the controller doesn't touch a running pod's resources. A pod evicted before then comes back at the move's size, which does no harm. Like volume growth, this is decided from what the cluster shows, not from memory: whichever replica owns the session after a handover writes the floor back when it finds a running pod and a template above the floor.

**A move is only offered where the volume can follow.** A session's workspace volume is ReadWriteOnce. With a storage class whose volumes are tied to a node (a bound PV with `nodeAffinity`, such as local-path), the new pod can only go back to the same node, so a move gains nothing. There, no move is offered; only the parking in step 1 helps. The runtime reads the bound PV's node affinity, which needs `get` on `persistentvolumes` in a ClusterRole. A storage class whose volumes attach on any node (network block storage, Ceph RBD) is what moves need, and docs/deploy.md says so.
3. **Whichever comes first wins.** A resize that goes through in place withdraws the offer, and the agent is told it has the memory. A move makes the resize moot.
4. **Until then, the pod has what it has.** The agent is told that heavy work may be OOM-killed before it moves, and that it can carry on with less (`cargo build -j2` saves about 0.7 GiB on a clean build).
5. **A session that goes idle without moving:** if the agent asked for the memory itself (below), the move happens at the first quiet moment, as an image roll does. If the loop asked for it, the runtime withdraws the resize instead, patching back to the size the pod has: its need ended with the work, and a Deferred resize holds room on the node meanwhile (the scheduler counts the larger of a pod's desired and allocated requests).

**When no node has room**, the moved pod waits, unschedulable, as any session pod does today. The room check parks quiet sessions anywhere in the cluster to make room for it, after 90 s, and the session's UI says why it waits. If it has waited 5 minutes with nothing left to park, the runtime gives up the move: it writes the pod's earlier size back into the template and deletes the waiting pod, so a pod at the earlier size takes the room the old one left, if it's still free. The agent is told that it didn't get the memory. While any moved pod waits for room, image rolls hold off, as they do now for any session pod that's short of room (`room::short_of_room`).

With one PriorityClass for every session pod, no session preempts another for a resize either: the scheduler's preemption for Deferred resizes (`InPlacePodVerticalScalingSchedulerPreemption`) preempts only lower-priority pods.

### The agent asks ahead of heavy work

A tool lets the agent ask for memory up to the cap before work it knows is heavy, e.g. "grow to 4Gi before a clean release build". It goes through the same resize, and answers with what came of it: done, at the cap already, or Deferred or Infeasible with the move offered. A size the agent asked for isn't shrunk until the session has been idle for the shrink delay. The session prompt says to ask before heavy work, and what a move costs. Asking for more than the cap isn't possible; the cap is a setting.

### Park and wake

**Every new pod starts at the floor**, except one started for a move, which starts at the size it moves for. A woken session starts small and grows again. That includes waking from a park, an image roll, and an eviction (the Sandbox's template is at the floor, except just after a move).

Keeping the size across a park would put every session that once built back at the cap, as today. Most wakes are for news or a message that needs no build, and a pod at the floor is the likeliest to fit on any node. A session that wakes into a build grows in a few seconds, or asks first. Its last stretch's peak is kept as a metric, so the measurement can show whether starting there would have saved moves.

### What it replaces

`session.memory` (`SLOPPOD_SESSION_MEMORY`, 4Gi) stays, and becomes the cap. Two settings join it: `session.memoryFloor` (`SLOPPOD_SESSION_MEMORY_FLOOR`, 1Gi) and `session.memoryStep` (`SLOPPOD_SESSION_MEMORY_STEP`, 1Gi). The threshold is a runtime setting, not a chart value, as volume growth's `growAt` is: `SLOPPOD_SESSION_MEMORY_GROW_AT` (0.7). A deployment that set `session.memory` keeps it as the most a session can have, and its pods start at the floor. The floor and the step are clamped to the cap. A deployment whose `session.memory` is below 1Gi, e.g. 768Mi, gets a floor equal to its cap, so its pods are placed at that fixed size and never resize, as today. A floor or step that isn't a quantity, or is zero, stops the runtime at startup, as other bad settings do. `CARGO_BUILD_JOBS` comes from the cap, as it comes from `session.memory` today. Until the runtime resizes, pods are placed at the cap, so deploying the settings before the resize loop changes nothing.

### Consequences

- Good: a session holds about what it uses, so, by a rough reckoning from the 7-day figures, about twice as many fit on the same nodes, and fewer are parked to make room or wait for it.
- Good: memory request stays equal to its limit, so a pod's node never OOM-kills it or evicts it for others' use, as before.
- Good: nothing that fits in 4Gi today stops fitting; at worst it waits for a move.
- Bad: use can outrun the loop. A reading every second, a link message, an API call and the kubelet's sync take a few seconds, and a build can allocate faster than that. Growing at 70% leaves 0.3–0.9 GiB, page cache that the kernel reclaims softens it, and the agent can ask ahead, but a pod can still be OOM-killed where it couldn't before. The measurement counts `oom_kill`s; if there are any, the threshold comes down, or the loop grows by more than a step when use climbs fast.
- Bad: a move ends the agent's commands and starts a cold pod: no page cache, and a build that has to read `target/` from disk again.
- Bad: a pod rarely shrinks in place after a build (page cache), so its size comes down only when it's parked or replaced.
- Neutral: room-making counts memory rather than pods, and looks at a node for a Deferred resize.

## More Information

- Builds on [ADR 16](0016-agent-sandbox.md) (Sandboxes), [ADR 17](0017-in-pod-supervisor.md) (the supervisor link), [ADR 25](0025-session-lifecycle.md) (parking, room for pods, volume growth, which this mirrors) and [ADR 38](0038-several-runtime-replicas.md) (only the owner resizes a session).
- Kubernetes: [Resize CPU and Memory Resources assigned to Containers](https://kubernetes.io/docs/tasks/configure-pod-container/resize-container-resources/) (read 2026-12-22, kubernetes/website at that date), and `validateMemoryResizeAction` in `pkg/kubelet/kuberuntime/kuberuntime_manager.go` for the check on decreases.
- Built in parts, in work item 01a24bd7: the supervisor's readings, the resize loop, the agent's tool and moves, and the measurement a week after deploy.
- 2026-12-23: what came of a move (the pod moved, placed short, or the move given up) and a growth that went through after the agent was told it couldn't fit are news the agent acts on, not information only. The agent ended its turn to move, so it carries on only from that notice, and the move's comes once the pod is on a node, before its agent is up: as information it rode along with whatever came next, and the quiet session was parked for its waits instead of carrying on.
