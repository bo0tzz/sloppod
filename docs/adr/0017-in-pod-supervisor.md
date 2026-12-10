# 17. An in-pod supervisor bridges the agent to the runtime

- Status: Accepted
- Date: 2026-10-26

## Context and Problem Statement

The agent adapter speaks ACP over stdio inside the session pod. The runtime needs to reach it. Something also has to restore and sync the agent's transcript blob ([ADR 1](0001-sessions-decoupled-from-directories.md)), apply per-session config after start ([ADR 16](0016-agent-sandbox.md)), and set up the checkout and tools.

## Considered Options

- The runtime runs the adapter through `kubectl exec`-style stdio streams
- A small supervisor in the pod that connects outward to the runtime

## Decision Outcome

Chosen option: **an in-pod supervisor**. It is part of the runtime codebase and runs as the pod's entrypoint. It:

1. Connects outward to the runtime over WebSocket, authenticated with a session-scoped identity, and reconnects with backoff.
2. Fetches the session config: instructions, settings, the transcript blob, the checkout spec and the tool set.
3. Prepares the pod: restores the transcript, checks out the session branch, links the read-only tool store.
4. Starts the agent adapter, bridges its stdio ACP to the runtime, and passes steering through.
5. Syncs the transcript blob back at the end of each turn.
6. Keeps the session's shutdown handlers ([ADR 10](0010-sessions-run-in-pods.md)), registered by the agent through a runtime tool.

On termination (`SIGTERM`, whether from preemption, eviction, a move, parking or a restart), within the pod's grace period, the supervisor:

1. Interrupts the agent, so no new model calls are made.
2. Runs the shutdown handlers in parallel, each with its own timeout, within a fixed share of the grace period.
3. Records each handler's result, plus every still-running process it didn't know about (command line and tail of its output).
4. Snapshots work in progress to the runtime ([ADR 19](0019-repositories-from-runtime-mirrors.md)), and syncs the transcript blob.
5. Sends the runtime a shutdown report, which becomes an inbox item when the session next runs.

The grace period is sized for handlers plus sync; the default is 90 s. A pod killed without a signal skips all of this, so the runtime records a lost pod and the next run starts from the last sync.

Being outbound-only, the supervisor needs no ingress to session pods. That fits default-deny policies and doesn't need the agent-sandbox router.

### Consequences

- Good: the runtime never needs exec access into pods, and the pod lifecycle is owned by one component.
- Bad: another binary to ship in the session image.

## More Information

Milestone 1, 2026-10-26: the session-scoped identity is the pod's projected ServiceAccount token (audience `sloppod`, from a ServiceAccount with no permissions). The runtime checks it with TokenReview, whose `authentication.kubernetes.io/pod-name` extra names the pod, and the pod's label names the session. No per-session secret is delivered, and the same works for pods from a warm pool. On termination the supervisor stops the agent and syncs the transcript; shutdown handlers and the shutdown report are not built yet.

2026-10-27: the agent's lifetime is the pod's, not the link's. When the link drops (a runtime deploy, a network blip) the supervisor keeps the agent running and holds its output. It tracks the requests still open in each direction: the turn's `session/prompt`, permission requests and questions. On reconnect, its hello reports the running agent and those requests. The runtime then attaches instead of launching: it takes over the turn and shows the open questions again. An agent whose session wasn't up yet is launched afresh. The runtime restart notice goes only to agents that had to be launched again. Either end drops a link that has been silent for 60 s; both send pings every 20 s. The supervisor reconnects with backoff for as long as it runs. A liveness probe (`sloppod-supervisor --check`) fails once the runtime hasn't been heard from for 10 minutes, so a wedged supervisor or a link that stays down ends in a container restart.

2026-10-28: the supervisor fetches the transcript files it's missing from the runtime (`GET /link/v1/transcript/{name}`, with the pod's token), streamed, instead of getting every file inline in its launch message. Inline, a long session's launch was one message of tens of megabytes, built in the runtime's memory at each launch, even though the files are almost always still on the pod's volume ([#211](https://github.com/bo0tzz/sloppod/issues/211)). The launch names the files the runtime has; a supervisor that says it fetches them (`fetch_transcript` in its hello) gets the names only, and an older one still gets them inline.

2026-10-28: the first part of the shutdown report is built. On `SIGTERM`, before stopping the agent, the supervisor lists the agent's commands that are still running: each outermost process under the agent that isn't one of its helpers, which are what ran under it when its session came up, before any turn (its CLI, MCP servers). A command counts whatever it runs, so one whose shell `exec`ed its program still does, and a helper started later counts too, erring on the side of busy. Each comes with its command line and, when it writes to a file as background commands do, the last 20 lines it wrote. It sends them to the runtime (`ShutdownReport`), which queues a notice to the session: the agent hears what was cut off when it next runs, and can start it again. Shutdown handlers, and snapshotting work in progress, aren't built yet. A pod stopped while its link is down sends no report. The supervisor also reports how many such commands are running (`Commands`), whenever the number changes.

2026-10-28: a new session image rolls out to running sessions at a quiet moment ([#28](https://github.com/bo0tzz/sloppod/issues/28)). Every five minutes, the runtime deletes the pod of each session that has been idle for 15 minutes, with no turn, nothing queued, no open question or permission request and none of the agent's commands running (the supervisor reports how many are, `Commands`), and whose pod runs an image other than the configured one. The Sandbox's controller then starts a new pod from the current spec, the same path an evicted pod takes: the supervisor sends its shutdown report and syncs, and the agent resumes with `session/load`. A session whose supervisor doesn't report its commands must have been idle for 2 hours. The pods stay immutable, with no in-place restarts.

2026-10-28: a session that stays busy keeps its pod on the old image, so its agent is asked to make room ([#230](https://github.com/bo0tzz/sloppod/issues/230)). Once its pod is over a day old and runs an image other than the configured one, the next sweep with no turn running sends the agent a notice: the pod will be replaced the next time the session is quiet, so wrap up or stop background work when it suits. Each session gets it once per image, remembered for as long as the runtime runs.

2026-11-03: the supervisor binary has a second job, as the agent's guard against a few shell commands that go wrong unnoticed ([#339](https://github.com/bo0tzz/sloppod/issues/339)): blanket staging, `pkill`, `pgrep -f` as a wait condition, and detaching inside a background task. Claude Code runs `sloppod-supervisor guard` as a `PreToolUse` hook on its `Bash` and `Monitor` tools; it reads the call on stdin and refuses with the reason and what to do instead. It's the supervisor because that's the one program of ours on every session image, which has no Python for a script and where shell can't read the hook's JSON reliably. It only prevents mistakes and isn't a boundary ([ADR 11](0011-enforcement-at-the-pod-boundary.md)): it reads commands roughly and lets through what it can't read.

2026-11-03: a session asked to make room for an image gets its new pod as soon as it's quiet ([#416](https://github.com/bo0tzz/sloppod/issues/416)). A busy session gets a notice every few minutes (a merge, a report, a review), each starting a turn, so it was never idle for 15 minutes, and its pod stayed on the old image though its agent did what the notice asked. Once the agent has been asked for the current image, the sweep replaces the pod once it has been quiet for a minute: no turn, nothing queued, no open request and none of its commands running, the minute giving the supervisor, which counts the agent's commands every 20 seconds, time to report what the last turn left running in the background; sessions that weren't asked keep the 15 minutes, as their agent may be about to pick work up again. The sweep runs every minute rather than every five. Which image a session was asked about is kept with the session (`image_nudged`), not in the runtime's memory, so a deploy doesn't ask again (one session was asked four times in a morning). An agent-side tool to say "replace my pod now" isn't built: the agent picks its moment by going quiet, which the sweep now acts on within a minute.

2026-11-03: `Commands` carries the commands' command lines too (`lines`, each cut to 300 characters), and is sent whenever they change, not only the count ([#413](https://github.com/bo0tzz/sloppod/issues/413)). The runtime keeps the last word live and puts it on the session (`commands`, `command_lines`), so a UI and a parent session can tell a session waiting on commands it started from one that's done. An older supervisor sends no lines, and those sessions show the count alone.


2026-11-06: the shutdown report of a session being parked no longer reaches its agent ([#454](https://github.com/bo0tzz/sloppod/issues/454)). Queued like any other notice, it woke the parked session at the next runtime start (ADR 4), undoing the park. Now, when the session is parked, the commands ended are recorded in its transcript as a notice the UI shows, and nothing is queued; a pod replaced for a new image or moved still tells the agent.

2026-11-06: the supervisor reports how much of the workspace volume is used, and its size (`Disk`, from `df`, every 5 minutes), for the runtime to keep with the session and show (#455).

2026-11-07: the supervisor also measures the workspace volume as its pod stops, after the agent and the transcript sync, and reports it (`Disk`), so a session parked from then on keeps a last value of what it holds. `df` reads the filesystem's counters and takes milliseconds, well inside the termination grace period.

2026-12-04: the supervisor restarts the agent in place when the runtime asks (`Restart`, to supervisors that say they can, `restart` in their hello): it stops the agent, syncs the transcript and ends the link, and the next link launches the agent afresh, which loads the session again. The runtime asks only when the session is quiet, to give the agent the MCP servers its grants changed to ([#323](https://github.com/bo0tzz/sloppod/issues/323), ADR 2). Before it starts the agent, the supervisor waits up to two minutes for the endpoints the launch names (`wait_for`: the grants' MCP servers and memory) to answer, anything but a gateway error; an MCP client that finds a server down at its start doesn't try it again. Those that still don't answer, it keeps trying every 15 seconds, and tells the runtime when they all do (`EndpointsUp`, on each link until the agent is restarted), for it to restart the agent. `AgentReady` carries the names of the grants' MCP servers the agent's session started with, so a runtime that restarts still knows them.

2026-12-05: the supervisor's local proxy also serves `/otlp/v1/<signal>` ([#487](https://github.com/bo0tzz/sloppod/issues/487)), where the agent exports its OpenTelemetry, as it serves `/inference` and the MCP routes: the pod's token goes on, and the runtime's sessions port forwards the export to the deployment's collector for that signal, without the token, so a session's egress doesn't change and only the runtime has to reach the collectors (`docs/deploy.md`, Telemetry). The `sloppod.*` resource attributes naming the session are set in the agent's environment, but the runtime doesn't rely on them: it decodes each export and stamps the calling session's attributes on it, replacing any `sloppod.*` attribute the agent set at any level (nested key/value lists included, as stores flatten them), dropping metrics named `sloppod.*` and replacing a `service.name` of `sloppod-runtime` (amended the same day), so an agent can't export data claiming another session or the runtime, whose quota gauges autopilot reads back (ADR 32). That takes uncompressed OTLP protobuf, which both agents are set up to send.

2026-12-05: opening the link's TCP connection has its own 5 s timeout; the 60 s one covers the handshake. In a runtime rollout (the Deployment is `Recreate`) a reconnect can reach the old pod as it goes away and be dropped without an answer; under the one 60 s timeout, three sessions took a minute to reconnect.

2026-12-05: the supervisor also reports the state of the session's checkouts (`Checkouts`, [ADR 25](0025-session-lifecycle.md), [#72](https://github.com/bo0tzz/sloppod/issues/72)): each repository directly under the workspace and each of its worktrees, wherever they are, with its commit, whether it has changes not committed (untracked files included), and how many commits of its HEAD are on no remote-tracking branch. Clones further down, such as scratch clones in `tmp`, aren't counted. It's sent with every `Disk`, as the pod stops, and when the runtime asks (`ReportCheckouts`, answered with `requested: true`), which it does as each turn ends. The git commands run off the link's loop, each given 20 seconds; a repository or checkout git can't read in time makes the report incomplete (`complete: false`), which the runtime doesn't take as showing the work pushed. Each report carries when it was started (`taken_at`), so of two that overlap, the one taken later stands whichever arrives last. The one sent as the pod stops, after the agent, is marked `last`: the workspace as it's left.

2026-12-06: the supervisor will also open streams for the runtime ([ADR 34](0034-reaching-what-a-session-serves.md)). On `OpenStream {id, port}` (or `{id, file}`), it connects to that port on `localhost` (or opens that workspace file, confined beneath the workspace) and dials a WebSocket back to the runtime's sessions port (`/link/v1/stream/{id}`, with the pod's token), copying bytes both ways. The link stays a control channel, and the pod stays outbound-only. It refuses its own `LOCAL_PROXY` port.

2026-12-06: the supervisor writes who the session's commits are by into git's config rather than having the runtime put one identity in the environment ([ADR 29](0029-grants-name-their-credential.md), [#305](https://github.com/bo0tzz/sloppod/issues/305)). A supervisor that says so in its hello (`git_identities`) gets them in its launch (`git_identities`: a default and per-repository identities), and again as they change (`GitIdentities`); an older one gets `GIT_AUTHOR_*` and `GIT_COMMITTER_*` as before.

2026-12-06: `AgentStarted` names the endpoints of `wait_for` that didn't answer in time (`missing`), and `AgentReady` keeps them, so a runtime that reconnects still knows them; so the runtime knows which of the grants' MCP servers the agent started without, and tells it of a newly granted one only once a start has it (ADR 2). Older supervisors don't say, and every server the agent was started with counts as there.

2026-12-07: `AgentStarted` also says how long each part of preparing the pod took (`stages`: name, start and end in milliseconds since the epoch, e.g. `clone` or `tools`), for the runtime's trace of the session's start (`sloppod.session.start`, `docs/deploy.md`). Older supervisors don't say.

2026-12-07: the session pod's token is the only way the runtime tells which session calls its endpoints (`/mcp`, `/memini`, `/servers`, `/inference`, `/otlp`), not the request's IP ([#196](https://github.com/bo0tzz/sloppod/issues/196)). Since 2026-10-28 the supervisor has served them to the agent on localhost (`LOCAL_PROXY`), attaching the pod's current projected token to each request, read from disk each time since the kubelet rotates it; the runtime checks it with TokenReview as it does the link's, trusting a checked token for a minute. Until now, a request without a token (from a supervisor older than that, or one that couldn't bind its local address and pointed the agent at the runtime directly) was still matched to a session by its pod's IP. Now the supervisor exits if it can't bind the address, the runtime refuses a link whose hello doesn't say it serves the endpoints (`local_proxy`), and a request without a pod's token is refused. The pod IP index is left only for keeping session pods off the user API, which refuses and never identifies. Egress names the session through its own Envoy listener ([ADR 11](0011-enforcement-at-the-pod-boundary.md), 2026-10-28).

2026-12-08: with several runtime replicas ([ADR 38](0038-several-runtime-replicas.md)), a session's live state is owned by one replica, the one its link is on. A supervisor that says so in its hello (`redirect`) follows `Redirect {address}` to the owner, at once and with no backoff. Once linked, it sends its local proxy's traffic, transcript fetches and stream dial-backs to the replica its link is on, which the hello's answer names, and falls back to the Service while the link is down. A redirected link and a link after the owner died both attach as after a runtime restart (2026-10-27). Not built yet.

2026-12-09: the runtime also asks for a `Restart` in the middle of a turn, when the owner asks for one (`POST /sessions/{id}/restart`): a turn that has had no word from its agent for minutes (`heard_at`) is one whose agent may not take a cancel either, as on 2026-12-06, when a starved agent sat on a turn for a quarter of an hour and a Stop seemed to do nothing.
The runtime asks only while none of the agent's commands run, by the supervisor's count, and not within a count's reach (22 s) of word from the agent or of its turn starting, since stopping the agent's process leaves a command it started running.
It sends `RestartInTurn` rather than `Restart`, and only to a supervisor whose hello says `restart_in_turn`: a pod started before then restarts the agent at once on `Restart`, and keeps its supervisor until the turn ends, so it isn't asked.
The supervisor looks for the agent's commands itself as it gets the request, since one can start between its last count and the request: if one runs, it keeps the agent and says so (`RestartRefused`, with the count), and the runtime drops the notice it would have given the next agent.
The owner's request has succeeded by then, so the UI goes on showing the turn, now with its command.
Otherwise it does as it does for a quiet one: it stops the agent, syncs the transcript and ends the link.
The runtime tells the agent at its next start that the user restarted it, as it does after a runtime restart cut off its turn, and the turn's messages go to it again.
Only the owner asks this of a busy agent; the runtime's own restarts still wait for a quiet session.

2026-12-10: preparing the pod that fails (a clone through egress that answers 503, say) is tried again on the same link rather than by dropping it and reconnecting, which tried every 30 s for as long as it failed. The supervisor sends `Error` with `retry_in_secs`, then a `Status` that says when it tries next, kept up to date each minute. It waits 5 s after an attempt that got through more stages than any before, and twice as long as last time after one that didn't, up to 5 minutes; the wait holds across links. The runtime's notice says the pod keeps trying, and a user's message or a change of grants while the agent isn't up sends `RetryLaunch`: a waiting supervisor relinks at once, so the launch it gets has the grants as they are now, and tries it at once and from the shortest wait again. One that arrives before the launch or while an attempt runs is kept, and the attempt, if it fails, relinks rather than waiting. While it waits, the supervisor drops a link silent for 60 s, as it does once the agent runs; while an attempt runs, only a link that closes ends it, as before. Older supervisors ignore `RetryLaunch` and drop the link as before.

2026-12-10: the session pod's ServiceAccount stays the shared one with no permissions, with a `kube` grant too ([ADR 2](0002-capabilities.md) and [ADR 11](0011-enforcement-at-the-pod-boundary.md), same date; [#585](https://github.com/bo0tzz/sloppod/issues/585)).
#585 proposed a ServiceAccount per session as the pod's own, with a second projected token for the API server.
The API server is reached through the session's listener instead, which attaches a token for a ServiceAccount of the session's that the pod never runs as.
So the pod's identity and its token (audience `sloppod`) don't change, and neither does the link's authentication.
What the pod gets is two files that aren't credentials:
- the in-cluster path, with the runtime's CA and a placeholder token, mounted in every session pod;
- `~/.kube/config`, which the supervisor writes from the launch and rewrites when the runtime sends a new one (`KubeConfig`) as `kube` grants change, like `GitIdentities`.
  An older supervisor doesn't say it can, and its sessions reach the API only through the in-cluster path.

2026-12-10: the supervisor writes files the user uploads to the session into `~/uploads` on the volume.
The runtime keeps an uploaded file's content in its blob store ([ADR 34](0034-reaching-what-a-session-serves.md)) until then, and sends it over the link in base64 pieces (`Upload`, to supervisors that say they take them, `uploads` in their hello) right before the prompt that links to it reaches the agent, so a prompt queued while the pod was down, or across a runtime restart, finds its files in place.
The supervisor writes only a name the shared helper (`upload_file_name`) leaves as it is, one plain path segment, in a directory of its own named by the upload's id (`~/uploads/<id>/<name>`), so the path the runtime links is the one it gets; it never writes over a different file there; it answers where it wrote it (`UploadWritten`), and the runtime then deletes the content.
The prompt carries a `resource_link` to the file, never its content (`docs/api.md`, `session/prompt`).
