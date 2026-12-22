# 38. The runtime runs as several replicas that share the sessions

- Status: Accepted
- Date: 2026-12-08

## Context and Problem Statement

The runtime runs as one pod, and its Deployment is `Recreate` ([#139](https://github.com/bo0tzz/sloppod/issues/139)). Every deploy takes everything down for a short while: supervisor links drop, UIs reconnect, model answers streaming through the runtime are cut off after 60 s, and the authorizer ([ADR 11](0011-enforcement-at-the-pod-boundary.md)) refuses all authenticated egress until the new pod is up. sloppod deploys about ten times a day (below), so this happens about ten times a day. There is also no room to grow beyond one pod.

Several parts of the runtime assume it is alone:

- **The hub** (`crates/session`) keeps each session's live state in memory: the agent's connection, the turn, the queue, open permission requests, what the agent is doing, and the stream of updates to its UIs. The supervisor link, the session's `/acp` subscribers, its `/mcp` calls and its preview streams ([ADR 34](0034-reaching-what-a-session-serves.md)) all meet there.
- **Background work** runs in loops in every process. It would run on every replica:
  - Some loops claim their rows in the database and would be safe: expired grants, highlights, waits ending, reviewer retirement, webhook deduplication, history backfill.
  - Some would act twice:
    - `proposals::resume_approved` lists approved proposals and carries each out without a claim. Two replicas starting together would open a pull request twice, or merge twice.
    - Autopilot adds a minute of slot time per pass (`count_slots`), serializes its passes with a process-local mutex (`PASS`), and starts a digest session without checking for one.
    - `waits::tell_untold` notifies a session before it marks the wait told.
    - A ChatGPT login's refresh token can be used only once, and only a process-local mutex guards it.
  - Some decide from the hub's memory. These include parking idle sessions, settling reviewers, rolling images, asking about commands, the usage-limit timer, and the utility session's idle park (`inference::park_idle`, which is not a quiet park). On a replica that doesn't hold the session, they decide wrongly.
- **Process-local state that should be global:**
  - Locks: `subsessions::SPAWNING` (the per-tree limit), `Inference.owners`.
  - In-process broadcasts that UIs subscribe to: `touched` sessions, quota and spend changes, webhook hints, MCP tool-list changes.
  - What the authorizer tells the rebase and board loops about pushes (`Rechecks`, `PushLog`).
- **The authorizer** reads grants and credentials, and holds nothing else. It can serve from every replica.

#139 named two directions: a leader that holds all live state while followers serve the stateless parts, or ownership per session. The owner set a constraint (2026-12-08): **a design where one lock-holding replica runs most things and the others idle isn't useful enough.** Sessions must spread across replicas. Background work must be split or deduplicated. The stateless parts must be served everywhere. A takeover lock can be a step, not the design.

### What one replica holds today

Measured on 2026-12-08 at `349f8a3`:

- **Hub memory per session is about 364 KB, and it is never freed.** Each session's `Live` has a `broadcast::channel(4096)` of `UiEvent`. A `UiEvent` is 64 bytes, and tokio allocates all of the channel's slots up front. Creating 1000 of these channels raised RSS by 364 MB. The rest of `Live` (queue, permissions, the tool map, a few mutexes) is a few KB. `Hub::live` inserts entries and nothing removes them. So a runtime holds one entry for every session touched since it started, parked and stopped sessions included. The owner's one repository has about 240 sessions, which is about 90 MB.
- **Each running session holds open:**
  - one supervisor link (a WebSocket, pinged every 20 s);
  - one `/mcp` GET stream for tool-list changes;
  - an `/inference` stream while a model answer comes back;
  - one connection per preview stream.

  Each browser tab holds one `/acp` connection, for every session it shows. The database pool has 16 connections.
- **Load is low.** From the cluster's metrics (cAdvisor and kube-state-metrics), over the 14 days to 2026-12-08:
  - **Session pods running at once:** 2.5 on average, 5 at the 95th percentile, and 10 at most. The supervisor links and `/mcp` streams number the same.
  - **The runtime container:** 130 MB of memory on average and 390 MB at most. Its CPU is 0.002 cores on average, and 0.06 cores at most in any 5 minutes.
  - **Deploys:** 144 runtime pods in 14 days, about 10 a day. Each is a `Recreate`, so each interrupts every running session.

  The runtime exports no gauge of its own for links, `/acp` connections or hub entries, so those figures come from pod counts. Adding the gauges is the first step below.

So **one replica handles today's load with a wide margin**: CPU is negligible, and a good part of its memory is likely the hub entries of sessions it no longer needs (about 90 MB of entries, by the figure above). The reasons for several replicas are deploys without downtime, about ten a day, and room to grow. The design should therefore not make each session's traffic cross between replicas when it doesn't have to. It should also cost nothing extra with one replica, which stays a supported setup.

## Considered Options

Who owns a session's live state:

1. **One leader holds all live state.** Followers serve REST reads and the authorizer, and proxy everything else to the leader.
2. **Ownership per session, as a lease in Postgres.** Connections are routed or redirected to the owner.
3. **No owner.** All live state moves into Postgres, and replicas coordinate through it (row locks, LISTEN/NOTIFY).
4. **Ownership per session by consistent hashing at a gateway** (Gateway API or an Ingress hashing on the session id).

How connections reach the owner:

- **a. Redirect:** the replica a connection reaches tells it where the owner is.
- **b. Forward:** the replica a connection reaches proxies to the owner over an internal link.
- **c. Route at the edge:** the gateway sends each connection to the right replica.

## Decision Outcome

**Chosen: ownership per session (2).**

- **The owner is the replica the session's supervisor link is on.** That replica holds a lease on the session in Postgres.
- **Supervisor links are redirected to the owner (a).** The pod then sends all of its runtime traffic to that replica.
- **UI and REST traffic is forwarded to the owner over a peer link (b).** `/acp` connections, REST writes and MCP tool calls are all handled this way.
- **Background work runs in one of three ways:**
  - Work that needs a session's live state runs on its owner.
  - Work over rows of the database is split between the replicas by per-row claims.
  - The few jobs that must run once in total each have a lease of their own, and the replicas share these leases out.
- **Reads and the authorizer are served by every replica.** Live fields that UIs read move into Postgres. Cross-replica pushes go through LISTEN/NOTIFY.

Why not the others:

- **A leader (1)** is what the owner ruled out. Every replica but one idles. A leader change also moves every session at once, so a deploy costs the same blip as `Recreate`, only shorter.
- **No owner (3)** puts every chunk of a reply and every steer behind a database round trip, plus a lock. The hub's ordering guarantees would have to be rebuilt in SQL: the `recording` mutex that orders a session's updates (#64), the `transition` lock between parking and waking, and the queue and its held batches (#237). That is a rewrite of `crates/session`, against a load that one process handles. The agent's connection is a WebSocket, and a WebSocket lives in one process anyway.
- **A gateway (4, c)** needs an Ingress or Gateway that can hash, and it still can't route the traffic that matters most:
  - The supervisor link and the authorizer reach the runtime through the ClusterIP Service, from inside the cluster, with no L7 hop to hash on.
  - A UI's one `/acp` connection carries many sessions: the open one, the dashboard's pushes and the usage meters (`docs/api.md`). There is no one session to hash it on.
  - Membership changes during a roll would move sessions in bulk, unless the hash ring follows our own leases, and then the leases are the design.
- **Redirecting UIs (a for `/acp`)** fails for the same multiplexing reason. A browser also can't reach a pod behind the Ingress by its IP.

### Replicas and liveness

- **Each runtime process registers itself in `runtime_replicas`:** a new id per process start, its pod IP, when it started, a heartbeat and a `draining` flag. It writes its heartbeat every 5 s.
- **A replica whose heartbeat is older than 20 s is dead.** Its leases are free to claim. A clean shutdown deletes its row, so its leases free at once.
- **A replica that cannot write its heartbeat for 15 s stops acting as owner, by itself.** It closes its supervisor links and `/acp` connections, and drops its session and job leases from memory. It does this before anyone else may treat it as dead (20 s). A replica cut off from Postgres can't record anything anyway.
- **Leases carry an epoch as a fencing token.** This catches the overlap the timers can't rule out (a paused process, clock skew).

### Session leases

- **`session_owners(session_id, replica_id, epoch)`.** A lease is valid while its replica is alive. There is no renewal per session: one heartbeat per replica keeps all its leases. So the cost doesn't grow with the number of sessions, and a dead replica's leases all lapse together.
- **Claiming is one statement.** It inserts the row, or takes it over if the holder is dead or the lease was released, and adds one to `epoch`. It returns the epoch, or nothing if another live replica holds the lease. The claiming replica then loads the session's state from Postgres, as a runtime does at startup today: queue, held batches, questions, usage limit and restart notice (`restore_*`).
- **The hub's writes of a session's state are fenced.** Saving the queue, appending to the event log and setting the phase each carry the epoch the writer holds, and do nothing if it is no longer current. A write that finds it stale makes the replica drop the session, and close its link and its subscribers' streams. Without fencing, two replicas that both think they own a session would both append to its log.
- **What claims a session:**
  - a supervisor link arriving for it;
  - any call that needs its live state when it has no owner. Examples are a wake, a prompt to a parked session, or a notice. The replica that handles that call claims the session.
  
  The session pod that starts next connects to the Service, reaches any replica, and is redirected to the owner.
- **Releasing:** a replica releases the lease of a session that has no link, no subscriber and nothing queued or held, once it has been like that for a few minutes. It then drops the session's `Live` entry, which ends the leak measured above. A parked session therefore has no owner.
- **Spreading:** sessions spread because what claims them (UIs, timers, webhooks, links reconnecting after a deploy) arrives at random replicas through the Service. Moving sessions deliberately is the same handoff as draining (below). A replica that holds clearly more than its share can hand quiet sessions to the replica with the fewest. That is the last step below, if the random spread turns out uneven.

### How connections reach the owner

**Supervisor link ([ADR 17](0017-in-pod-supervisor.md)):**

- The supervisor connects to the Service, as now. If the replica it reaches can claim the session, or already owns it, the link stays there. If another live replica holds the lease, the hello is answered with `Redirect {address}`, and the supervisor connects to that address at once, with no backoff.
- No policy change is needed: the session pod's egress rule to the runtime selects the runtime's pods by label (`toEndpoints`, `crates/enforcer`), not the Service.
- **Once linked, the supervisor sends all its runtime traffic to the replica its link is on.** That is its local proxy (`/mcp`, `/inference`, `/servers`, `/memini`, `/otlp`), transcript fetches and stream dial-backs. The hello's answer names that replica's address. While the link is down, the supervisor falls back to the Service. So an agent's tool calls, its question to the user and its `/mcp` stream land where its session lives, without a hop between replicas.
- A supervisor that doesn't say it follows redirects (`redirect` in its hello) is linked wherever it lands. That replica claims the session, taking it over if needed, which is the old single-replica behaviour. Pods roll to a new image when quiet (ADR 17, 2026-11-03), so this lasts a day or so.

**Preview streams ([ADR 34](0034-reaching-what-a-session-serves.md)):**

- `OpenStream` gains the address to dial back to. The replica that holds the browser's request asks the owner over the peer link to open a stream to *itself*. The owner sends `OpenStream {id, port, to}` on the link, and the supervisor dials `to` directly. The bytes go pod → edge with one hop, and the owner only relays the request to open.
- This settles what ADR 34 left "for that day".

**UIs and REST writes, through the peer link:**

- Every replica serves an internal **peer port**. Only other runtime pods can reach it (the chart's NetworkPolicy), and it is authenticated with mTLS from the runtime's CA (`crates/enforcer`'s `tls`), which every replica already loads.
- A replica keeps at most one peer connection to each other replica, multiplexed.
- The hub's session calls go behind one interface, a `SessionHandle` with a local and a remote implementation. These are the calls: prompt, steer, cancel, answer a question or permission, take a message out of the queue, change the model, park, wake, notify.
- A replica handling a call for a session finds its owner:
  - itself: the call runs locally;
  - another live replica: the call is forwarded;
  - none: it claims the session and runs the call locally.
- **`/acp`:** the replica a UI connects to (the edge) handles the connection.
  - For `session/load` it replays the history from the event log in Postgres itself. Then it subscribes to the session's live updates at the owner from that `seq` on, and the owner streams `UiEvent`s to it over the peer link.
  - If the owner goes away, the edge looks up the new owner when the lease is claimed again (a NOTIFY on claims), and subscribes again from the last `seq` it passed on. The UI sees a pause, not a reload. Open permission requests are sent again on subscribing, as a reconnecting UI gets them today.
- **REST:** writes that touch live state go through `SessionHandle`. Everything else, reads included, is served by the replica the request reaches.
- **MCP:** calls from a session pod already reach the owner, because the supervisor sends them there. When they don't (a link down, a call from a replica's own utility session), the tools that touch the hub forward through `SessionHandle` like REST.

### What every replica serves

- **REST reads.** `Hub::session_api` adds live-only fields to a session's row: open permission requests and questions, the agent's commands, and `doing`. The owner writes them to Postgres instead, at most once a second, as the push to UIs already gathers them. So a read needs no hub. Questions are already stored.
- **Pushes that aren't one session's updates go through Postgres `LISTEN/NOTIFY`.** These are sessions `touched` (the dashboard), quota and spend changes, webhook hints, grant changes for `/mcp` tool lists, lease claims, and changed proposals, highlights and secret requests for the UIs following their sessions.
  - Each replica holds one listening connection and feeds what it hears into the in-process channels it has now. Payloads are ids only.
  - A changed proposal's notification carries its id. The receiving replicas read the proposal's row, then tell the UIs following its session there. The sending replica also signals the session as `touched`, so receiving the proposal doesn't touch it again.
  - A notification missed while the listener reconnects counts as "everything changed" for the replica's UIs, which then read again, as they do on reconnecting.
  - `work_session_moved` already works this way.
- **The authorizer ([ADR 11](0011-enforcement-at-the-pod-boundary.md))** serves from every replica, unchanged in what it decides.
  - Envoy's `sloppod-authz` cluster points at the addresses behind the authorizer's Service (`<release>-authz`, not headless: see More Information), balanced by Envoy, instead of its ClusterIP. The gRPC connection is long-lived, so through the ClusterIP each session's listener would stick to one replica.
  - Its side effects that other loops read move to Postgres: push admissions for rebases and the board (`Rechecks`, `PushLog`) become rows plus a NOTIFY.
  - Writes of a session's egress are serialized by the session's advisory lock, not its `Live` mutex, because a grant can change on any replica.
- **Model answers** (`/inference`) and **`/servers`** stay stateless proxies, served wherever they arrive.

### Background work

Each loop falls into one of three classes:

**1. Needs the session's live state: runs on its owner, over the sessions it owns.**

- These jobs: idle parking, `park_settled`, parking finished sub-sessions, `ask_about_commands`, `roll_images`, `restart_out_of_date`, `restart_if_due`, the usage-limit timer, settling reviewers, a review round's watch (`watch_round`), and the utility session's idle park.
- A session with no owner has no link, so there is no live state to decide from. That covers parked sessions, and a running pod whose link is down, which is claimed again when its supervisor reconnects. The jobs that act on parked sessions (archiving, releasing their storage) are class 2.
- The jobs need no change beyond iterating over the owned sessions instead of all of them. With one replica, that is all of them.

**2. Works through rows: every replica runs the loop, and each row is claimed before it is acted on.**

- **Claims:** `UPDATE … SET claimed_by = $replica, claim = claim + 1 WHERE id IN (SELECT … FOR UPDATE SKIP LOCKED LIMIT n) RETURNING …, claim`. A claim lapses with its replica's heartbeat, so a dead replica's rows are picked up again. The replicas split the work.
- **A lapsed claim doesn't stop its worker by itself.** A worker can pause for longer than 20 s and then carry on, while another replica holds a newer claim on the same row. So a claim alone gives only "one worker at a time, unless one paused". These rules make the effects safe, and say what happens where they can't:
  - **The claim is checked where the effect is recorded.** Every write that finishes or advances a claimed row carries the claim number it was taken with (`WHERE id = $1 AND claim = $2`). A stale worker's write does nothing, and the worker stops. This is the session lease's epoch fencing, applied to rows.
  - **Effects inside sloppod are checked against their producer, and deduplicated by a receipt.** Each notice a claimed row produces carries a stable id made of its row and kind (such as the wait's id) and the claim number it was produced under. Enqueueing it is one transaction that:
    1. checks that the producing row still has that claim and isn't finished (`SELECT … WHERE id = $row AND claim = $claim AND done_at IS NULL FOR UPDATE`), and drops the notice if not;
    2. inserts `(session_id, notice_id)` into `notice_receipts`, and drops the notice if the receipt is already there;
    3. stores the queue.

    The first check stops a stale worker, however long it was paused: its claim is no longer current, or its row is finished. The receipt covers the one case the check lets through, a new claim on a row whose notice an earlier claim already delivered before its worker died. A receipt is deleted with the producer's row being finished, not on a timer, because once the row is finished step 1 rejects every later attempt.
  - **Effects outside sloppod run under a lock that a pause can't lose.** A proposal's execution holds a session-level advisory lock on the proposal (`pg_try_advisory_lock`) on a connection taken from the pool for as long as `carry_out` runs. A paused process keeps its connection, so it keeps the lock, and a replacement that finds the lock taken leaves the row for later. The lock goes only when the connection does: the process died, or Postgres dropped it. Executions are few and take seconds, so this holds a connection briefly and rarely.
  - **What's left is a connection lost mid-execution, and that is reconciled, not prevented.** A replica whose Postgres connection drops while it creates something can't know whether the create happened, and neither can the next attempt. GitHub offers no idempotency key for most creates, and looking for a marker before a `POST` doesn't make the `POST` conditional. So each proposal kind says how it reconciles:
    - **Naturally unique:** creates that GitHub itself refuses to repeat need nothing. A second pull request for the same head and base is refused, a merge of a merged pull request is a no-op, and a grant can be stored keyed on the proposal.
    - **Not unique:** creates such as an issue or a comment are never retried automatically after an uncertain attempt (the proposal was `executing` with a lapsed claim). The old attempt's request may still be in flight and land after any search, so no number of searches makes a retry safe. The next attempt only searches for the proposal's marker, which each such create carries. If it finds what the proposal asked for, it records that as the outcome. If not, the proposal goes to `failed` with "may have been carried out; check", and the user retries it or not. This loses nothing: the event is a Postgres connection dropping in the seconds a create takes, and the user decides once.

    This replaces "look before you act" (#326) for retries after an uncertain attempt, where it only works if attempts can't overlap.
- **Stopping voluntarily is not lapsing.** A replica that is draining, or that steps down after 15 s without a heartbeat, first cancels its claimed work and job runs, and waits for them to stop (a few seconds, bounded). Only then does it release its claims and leases. So a handover by choice has no overlap at all; only a paused process can cause one.
- **Proposals ([ADR 3](0003-proposals-and-trusted-executor.md))** move from `approved` to `executing` under a claim, and `resume_approved` takes only unclaimed rows or rows whose claim lapsed.
  - An execution cut off by its replica's death, or by a pause past its claim, is tried again by another, under the rules above: only once its advisory lock is free, with its outcome recorded only under the current claim. After an uncertain attempt, a create GitHub would repeat is not retried but searched for, and failed for the user if it isn't found.
- **Notices to sessions** are claimed, sent through `SessionHandle` with their stable id, then marked done under the claim. If a replica dies or pauses in between, the notice is sent again, and the check against its producer or its receipt drops the copy, whether or not the first was already delivered.
  - `tell_untold` is reordered to this.
  - The notice lands in the queue on the session's owner, because `SessionHandle` puts it there.
- **These loops:**
  - waits firing and being told;
  - highlights;
  - grant expiry;
  - archiving and purging;
  - releasing unused storage;
  - copied workspaces;
  - semantic embedding;
  - merge watches and watched pull requests;
  - autopilot runs. Each run is passed over under its advisory lock (below), which replaces the `PASS` mutex; measuring and filling it by one replica about once a minute (More Information, 2026-12-14); the owner's stop and the digest's start take the same lock. `count_slots` counts each minute of the clock once, and the digest is started only `where digest_session is null` and none failed.
- **Webhooks:** a delivery is handled by the replica GitHub's request reaches, which records it, deduplicated by delivery id as now. Its hint goes out by NOTIFY, so every replica's watchers hear it.
- **Process-local locks become advisory locks.** Each is a session-level `pg_advisory_lock` on a connection opened for it, outside the pool, and held until the work under it ends. A paused process keeps its connection, so it keeps the lock, and a process that died loses it with the connection. A replica holds at most 8 such connections at once. It waits on a key held elsewhere with none: it tries the key (`pg_try_advisory_lock`) and, if it's taken, lets the connection go and tries again after a pause (More Information, 2026-12-14). The locks:
  - `SPAWNING`, on the session tree's root;
  - the ChatGPT refresh, on the credential, so a single-use refresh token is used once;
  - one judgement per owner in `Inference`, on the owner;
  - each autopilot run, for a pass over it.

**3. Must run once in total: a job lease each.**

- **The jobs:**
  - the cluster-wide part of the startup reconcile (the shared Envoy listener, leftovers);
  - `room::check`, which must count once. It picks the sessions to park to make room from the stored live fields, and parks each through `SessionHandle`, so the owner makes the quiet check;
  - announcing quota resets is not among them: see "2026-12-09: quota resets kept as rows" under More Information;
  - polling ChatGPT logins and LiteLLM spend;
  - reading GitHub tokens' reach again, hourly ([ADR 29](0029-grants-name-their-credential.md), 2026-12-10);
  - polling GitHub for what work items link to, and following undecided proposals (More Information, 2026-12-14);
  - the quota and autopilot gauges, so the series aren't doubled.
- **`job_leases(name, replica_id, epoch)`** works like a session lease and lapses with its replica. A job run checks its lease's epoch where it records what it did, as claimed rows do.
- **Jobs are shared out:** a replica takes a free job only while it holds no more jobs than any other live replica. So with three replicas and six jobs, each runs two. A draining replica releases its jobs first.
- **Today's startup reconcile splits up.** Its per-session part (placing each active session, restoring queues, questions and limits) runs when a replica claims the session. A session whose pod is running gets claimed as its supervisor reconnects. Active sessions with no link (a pod that is starting or lost) are claimed by a class 2 sweep, which places them, as the reconcile does now.
- **Startup tasks that must happen once:**
  - Migrations run under sqlx's own advisory lock, so two replicas starting together don't both apply them.
  - Creating the CA Secret tolerates `AlreadyExists` and reads the winner's.

### When an owner dies

1. Its pod goes away. Its links drop at once if its TCP connections reset, or within 60 s if they go silent (ADR 17's ping timeout).
2. Its heartbeat stops, and after 20 s its session and job leases are free.
3. Each supervisor reconnects through the Service, with backoff. The replica it reaches claims the session (epoch + 1) and **attaches**:
   - the agent is still running in its pod;
   - the hello reports the open turn and requests;
   - the queue and held batches come from Postgres.

   This is the path a runtime restart takes today (ADR 17, 2026-10-27; #237). `dev/e2e.sh`'s "runtime restart mid-turn" already tests it.
4. Edges with subscribers to those sessions subscribe again when the claims are announced. UIs connected to the dead replica reconnect to `/acp`, as they do after a deploy now, and resume from `after`.
5. Rows it had claimed are picked up again once its claims lapse. Jobs it held are taken by others.

What a session loses is the same as in a runtime restart today, and it happens to a fraction of the sessions instead of all of them.

### Deploys

**The Deployment becomes `RollingUpdate`, `maxSurge: 1`, `maxUnavailable: 0`.**

On `SIGTERM` a replica **drains**:

1. It fails its readiness probe and sets `draining`. The Service stops sending it new connections, and no other replica hands it anything.
2. It cancels its job runs and claimed work, waits for them to stop, then releases its job leases and claims. Others take them within a heartbeat.
3. It hands off its sessions:
   - Each goes to the live, non-draining replica that owns the fewest. During a roll, that is mostly the new pod.
   - The handoff moves the lease to the target in one statement (epoch + 1). The draining replica then sends its supervisor `Redirect {address}` and closes the link.
   - The supervisor's agent keeps running (ADR 17), and the target attaches as in "When an owner dies", without the wait.
   - Quiet sessions go first. A session mid-turn is handed off like the rest, since attaching takes over a turn. Waiting for turns to end would hold a deploy for as long as the longest turn.
4. It closes its `/acp` connections with "going away". UIs reconnect to another replica and resume.
5. It lets model answers in flight finish (`endpoint::DRAIN`, 60 s, as now), and exits. A shutdown deletes its `runtime_replicas` row.

The grace period of 75 s stays. Handing off a session is a few statements and a message, so the drain is bounded by `/inference`, as now.

- **Migrations become expand-then-contract.** During a roll, the old and the new runtime run against one schema at once, so a migration must not break the code before it. A column is dropped, or a meaning changed, one release after the code stops using it. The migrator also runs with `ignore_missing`, so an old replica that restarts mid-roll still starts against a schema one migration ahead. This rule goes into `AGENTS.md` with the step that turns rolling deploys on. Until then `Recreate` stays, and so does the old freedom.
- **The peer link and the supervisor's redirect are versioned** like the supervisor link: each side says what it supports in its hello. An old and a new replica can then hand sessions to each other in the middle of a roll.

### What changes elsewhere

- **ADR 17:**
  - The supervisor follows `Redirect`.
  - It sends its local proxy's and dial-back traffic to the replica its link is on.
  - It says `redirect` in its hello.
  - `OpenStream` names where to dial.
- **ADR 34:** the stream comes back to the replica that holds the browser's request, named in `OpenStream`, which replaces the single-replica assumption.
- **ADR 11:** the authorizer gains redundancy. The "no redundancy of its own" in Decision Outcome no longer holds: losing a replica costs a reconnect, not all egress. Envoy reaches every replica through the endpoints of the authorizer's Service.
- **ADR 10:** nothing changes about pods. A session's pod is unaffected by which replica owns it, and a handoff doesn't touch it.
- **ADR 14:** the runtime stays one binary, now made for running as several replicas. The "one process" assumptions in code comments (`crates/github`'s push log among them) go with the steps that remove them.
- **ADR 15:** Postgres also holds who owns what: replicas, session leases, job leases, row claims. It carries the cross-replica pushes (`LISTEN/NOTIFY`).
- **The chart:**
  - a `replicas` value (default 2), `RollingUpdate`;
  - a `PodDisruptionBudget` with `maxUnavailable: 1`, when there is more than one replica;
  - preferred anti-affinity across nodes;
  - a Service of its own for the authorizer (`<release>-authz`), not headless; no Service for the peer port, which replicas dial at the pod IPs they registered (More Information);
  - a NetworkPolicy rule letting only runtime pods reach the peer port.

  The main Service and the Ingress are unchanged. Nothing needs sticky sessions. One replica stays a supported setup: it owns every session and every job, and nothing is forwarded.

### Built in steps

Each step is worth shipping on its own, and the runtime keeps running as one replica, `Recreate`, until step 5.

1. **Measure and stop the leak.**
   - Add gauges for hub entries, supervisor links, `/acp` connections and `/mcp` streams.
   - Drop a session's `Live` once it has no link, no subscriber and nothing queued or held for a few minutes.
   - Write `runtime_replicas` with its heartbeat.

   This is worth shipping alone for the memory it frees and for the numbers this ADR could only estimate from pod counts.
2. **Make background work safe to run twice.**
   - Claims with claim numbers for proposals, waits, highlights and the other class 2 loops, checked where each records its outcome; notices checked against their producer's claim, with receipts; the advisory lock around proposal execution, and uncertain non-unique creates failing for the user; and `tell_untold` reordered.
   - Autopilot's per-run lock, `count_slots` and the digest guard.
   - Advisory locks for `SPAWNING`, the ChatGPT refresh and the judgement per owner.
   - Job leases for class 3.

   This removes the double execution #139 warns of. It also covers the overlap a crash-looping pod or a manual second pod causes today.
3. **Serve reads and pushes from anywhere.**
   - Live fields move into Postgres.
   - `LISTEN/NOTIFY` for touched sessions, quotas, spend, webhook hints, grant changes and the push admissions.
   - Envoy reaches the authorizer on every replica, through the endpoints of its Service.

   With one replica, the gain is decoupling: the hub no longer serves reads.
4. **Session leases and the peer link.**
   - `session_owners` with fencing.
   - The supervisor's redirect and owner-directed traffic, shipped in the session image first.
   - `SessionHandle`, local and remote.
   - `/acp` subscriptions at the owner.
   - Class 1 jobs over owned sessions.
   - `OpenStream`'s `to`.

   Tests run two runtimes against one database. `dev/e2e.sh` gets a two-replica scenario.
5. **Drain and roll.**
   - Handoff on `SIGTERM`.
   - The chart: `RollingUpdate`, two replicas, the PDB, the headless Service, the NetworkPolicy and anti-affinity.
   - The expand-then-contract rule in `AGENTS.md`.

   This is where #139 is done.
6. **Rebalance,** if the gauges from step 1 show the random spread is uneven. A replica over its share hands quiet sessions to the one with the fewest.

### Consequences

- Good: deploys stop interrupting sessions. A session is handed off in seconds and its agent never stops. The authorizer is never down for everyone at once.
- Good: every replica does real work. Each owns a share of the sessions and runs a share of the jobs, and all of them serve reads, `/acp` and the authorizer.
- Good: the steps that come first fix real faults with one replica too: the hub's memory that never goes, a proposal that could be carried out twice, a notice sent before it's marked.
- Good: losing a replica costs what a runtime restart costs today, and only for its share of the sessions.
- Bad: a second internal protocol (the peer link) to version and test, and a `SessionHandle` boundary through the hub, which is the runtime's largest module.
- Bad: when a UI's `/acp` connection is on a replica other than the session's owner, the session's live updates cross a hop between replicas. That is cheap at today's load, but it is a second place for a stream to stall.
- Bad: correctness now leans on Postgres for leases and fencing. A replica cut off from Postgres stops serving its sessions after 15 s, even if its links are fine.
- Bad: migrations lose the freedom of `Recreate`: expand, then contract a release later.

## More Information

- Issue: [#139](https://github.com/bo0tzz/sloppod/issues/139). Design first, chosen by the owner on 2026-12-08, with the constraint quoted in the Context.
- The inventory of background work and process-local state above was made against `349f8a3`. A step that changes a loop should check that loop's current code, not this list.
- Considered and set aside for the lease: a session-level `pg_advisory_lock` per owned session, on one long-lived connection per replica. Liveness would come free with the connection, and the lock would go the moment it dropped. But Postgres doesn't say which replica holds a lock without joining `pg_locks` on backend pids. A lock lingers until Postgres notices a half-open connection, which can take minutes without TCP keepalives tuned. And every owned session takes a slot in the shared lock table. Rows with a heartbeat are visible, can be queried, and lapse on a timer we choose.
- 2026-12-09: Autopilot runs take an advisory lock per pass, not a row claim as first written. What a pass does (starting and waking sessions, standing approvals, placing pods) can't all be fenced by a claim number. A claim that lapses on a heartbeat would let a paused pass carry on while another replica passes over the same run, so both could fill the last free slot. That is the case "effects outside sloppod run under a lock that a pause can't lose" covers, as for proposals. The owner's stop takes the same lock, so it waits for a pass that is starting sessions, as it waited for `PASS`. Lock connections are opened outside the pool, so waiters can't use up the pool that holders need, and capped per replica, so they can't use up Postgres either.
- 2026-12-09: quota resets kept as rows (step 2e). Announcing quota resets moved out of class 3. A lease can't promise an announcement: the replica holding the lease may not have planned the reset, the lease may move at the boundary, and a later poll may replace the window with its next period before anyone looks. Instead, each credential's resets are kept in `quota_resets` as its quota is stored, one row per reset of a window or end of a limit. A reset that has passed stays for two days, announced or not, while the next period gets a row of its own. A report that moves a passed reset a little later gets a row that tells the UIs at the new time but isn't announced again. Every replica looks once a minute, and at the next reset. The first replica whose `update … set announced_at` takes a passed reset announces it. So each reset is announced once, by any replica that is alive at the boundary or starts within a day of it. The announcement is an event, and events are best effort: a replica that dies between taking a reset and emitting its event loses that one, as an event in its exporter's buffer is lost. Every replica pushes the new quota to its own UIs, reading which resets passed since it last looked. The class 3 jobs that remain are the shared listener, the leftovers sweep, `room::check`, the ChatGPT and LiteLLM polls, and the quota and autopilot gauges. Their runs record under a fence: the lease's row is locked `for share` in the transaction that writes, so a takeover waits for the write to finish. The listener's Kubernetes write is made while that lock is held, and is conditional on the config's `resourceVersion` as read just before (or is a create when there is none). So a write that lingers on the API server after its lock went, through a timeout or a lost connection, can't land over a newer holder's. A replica that stops waits for its job runs instead of cancelling them. If a run outlasts the wait, the replica doesn't deregister, and its leases lapse after it exits.
- 2026-12-09: the authorizer's Service isn't headless. Step 3 ([#755](https://github.com/bo0tzz/sloppod/pull/755)) put it on the headless `<release>-peers`, and every authorized request failed with a 503 from Envoy. Cilium's agent only watches headless Services' EndpointSlices when its own Gateway API or Ingress controller is on (`EnableHeadlessServiceWatch`, [cilium/cilium#40763](https://github.com/cilium/cilium/pull/40763)), so it gave Envoy's EDS cluster no endpoints. The authorizer now has a ClusterIP Service, `<release>-authz`, used only for the endpoints Cilium hands Envoy; nothing sends to the ClusterIP. A new name, because a Service's `clusterIP` can't change, so making `-peers` a ClusterIP Service would have left it headless on upgrade. `dev/e2e.sh` didn't catch it because none of its requests went through the authorizer; one does now.
- 2026-12-13: class 1 jobs and `OpenStream`'s `to` (step 4e). A replica owns a session for these jobs while its hub holds the session's lease and has loaded what the session left (`Hub::owns`); a hub that isn't one of the replicas, as in tests, owns every session. Idle parking, `park_settled`, parking finished sub-sessions, `ask_about_commands`, `roll_images`, `restart_out_of_date` and the utility session's idle park go over the owned sessions only, and so does the periodic reconcile's putting back of an active session's pod or egress, which runs under the hub's transition lock. Settling reviewers parks only owned ones; removing a retired reviewer's pod needs nothing live, so every replica still does it. `restart_if_due`, which a grant change calls on whichever replica made it, does nothing where the session isn't owned, and the owner's minute sweep restarts the agent instead. The usage-limit timer carries a session on only if its replica still owns it, and following quota changes moves only owned sessions' waits. A review round is watched on every replica, once per process, and found every minute (`resume_round_watches`), since the reviewer may be owned elsewhere or move; only the replica that owns the reviewer counts its turns, records the wait for its usage limit, reminds it, or hands the round over when it times out.
- 2026-12-13: the per-session part of the startup reconcile is the class 2 sweep `claim_unowned`, at startup and every minute after. It lists the sessions with no live owner that are active and not deleted, or that have a queue, a question or a usage limit kept. A session that has been starting for less than 10 minutes is left to the replica starting it, which claims it as it records its first message. Each listed session is claimed without taking it over, so two replicas sweeping at once take each session once, and the claim loads its queue, questions and limit. An active one that has no link on the claiming replica is marked disconnected and placed, and told its turn was cut off if it was in one, as the startup reconcile did. Startup no longer places or restores every session: after a clean shutdown, all leases are free and the startup sweep takes everything; after a crash, the dead replica's sessions are left until its heartbeat lapses (20 s), to the next sweep or to their supervisors reconnecting. A session claimed as its supervisor links isn't placed, so its Sandbox may still name an older image; `roll_images` places a session again before replacing its pod, so the new pod has the current image.
- 2026-12-13: judgements (ADR 26) still wait for the utility session's agent on the replica they run on, which links only on its owner. With one replica that's always so; forwarding a judgement to the utility session's owner is left for the step that turns on several replicas.
- 2026-12-13: a handoff (Deploys, step 3) sends `Redirect` before it moves the lease, not after. A supervisor sends what its agent says as it reads it, so moving the lease first would drop whatever was already on the link to the old owner, which writes nothing once the lease is gone. Now the draining replica sends `Redirect` while it still holds the lease. The supervisor stops reading its agent and ends the link. The old owner records everything that arrived before the link closed, waits for a turn or steer whose answer was among it to store what that settled (so the next owner doesn't send it again; a session where that takes over 3 seconds is kept), then moves the lease in one statement as before. What the agent says after that waits in its pipe for the next link. A supervisor that reaches its new owner before the lease does waits there, up to 10 seconds, while the session's owner is a live replica that is draining, rather than taking the session over; if the owner still has it then, the link is refused and the supervisor tries again. Such a supervisor's link claims the session only if no other live replica holds it, so an owner that starts draining between the lookup and the claim isn't taken over either. A replica that can't mark its row draining hands nothing off, since the others wouldn't know to wait. A draining replica also closes any link that attached as it started to drain, so a session it released as unlinked keeps no link there. Only a session whose agent is up is handed off: a supervisor still preparing its pod or agent doesn't follow `Redirect`, so it keeps its link until the replica exits, as with one replica. The handoffs have a deadline (20 s). Sessions not reached by then are kept, and their leases go as the replica deregisters. A session whose state is busy is handed off last, so it holds up no other. A handoff already started is finished first: waiting for the link to close (5 s) and for answers to settle (3 s), then each of its later steps for at most 2 seconds past the deadline, so the drain still fits in the grace period.
- 2026-12-14: the chart turns rolling deploys on (step 5): `replicas` (default 2), `RollingUpdate` with `maxSurge: 1` and `maxUnavailable: 0`, a `PodDisruptionBudget` with `maxUnavailable: 1` when there is more than one replica, and preferred anti-affinity across nodes when no `affinity` is given. It has no `<release>-peers` Service, headless or not: a replica dials the others at the pod IPs they registered in `runtime_replicas`, and their certificates name the role (`peer.sloppod.invalid`), not a host, so nothing looks the peers up by name. The NetworkPolicy rule letting only runtime pods reach the peer port came with step 4. With one replica, a deploy also surges a second pod first, so the old one hands its sessions to the new one as it drains. Judgements (the 2026-12-13 note) now run where the utility session's agent is linked: the replica asking forwards the command to the owner over the peer link (`Call::Run`), which marks the utility session used there, so its idle park sees it. A runtime from before step 4 assumes it is alone, so upgrading from one is done without overlap (docs/deploy.md).
- 2026-12-14: what the two-replica audit left. Polling GitHub for what work items link to (`work::poll`: the linked issues and pull requests, the sweep for issues no item links, and the slow pass over links) and following undecided proposals (`proposals::follow_undecided`) are class 3 jobs (`work_poll`, `undecided_proposals`), not class 2 loops: every replica made the same GitHub reads, and their writes were already safe to repeat, so a lease is all they need. Every replica still hears GitHub's deliveries, so the holder acts on each. Following sessions and proposals as they move stays on every replica: it reads only the database. Waits for a deploy (`wait_for`'s `deployed`) stay on every replica, each asking about each open wait once against its own build: during a roll the replicas run different builds, and a wait ends once any of them has its commit. Every replica still passes over every run under its lock, ending it, telling its sessions to wrap up and parking the idle ones it owns on its own tick, but a run is measured and filled by one replica at most every 50 seconds: under the lock, a replica takes that part unless another took it within the last 50 seconds (`autopilot_runs.passed_at`), so the run is paced, and its `sloppod.autopilot.paced` event recorded, about once a minute. The owner's start or wind-down fills every run at once, whoever filled it last. The run's last pace is kept with it (`autopilot_runs.pace`): the API reads it there, whichever replica answers, and every replica reads every going run's pace into its own on each pass, for the gauges, so a run that stopped elsewhere isn't reported. A process-local lock's waiter no longer holds one of the 8 lock connections while another replica holds the key: a holder that takes a second lock, as the cost estimates' pass does a judgement's, could otherwise wait for a connection held by a waiter that waits on it. A rebase's recheck and the board's update after a push run on the replica whose authorizer let the push through, and a stopping replica waits up to 20 s for them, alongside its job runs and claimed work. A recheck still going then is resumed elsewhere: the push's session, owner, credential and commit are kept with its branch's `push_rechecks` row, with the admission they belong to and the replica rechecking it, and every 30 s each replica takes over (`update … set rechecked_by`) the rows of a branch's latest admission with pull requests still waiting whose replica is dead or gone, and rechecks them from the start. A recheck that can't read its credential gives up (`recheck_admission` cleared) and tells its session, once, of all the replicas that may run it; its pull requests stay waiting for the branch's next push. One taken from a replica that only paused may finish there too; whichever holds the branch second finds no pull request waiting and leaves them. A row an older release admitted to keeps nothing to resume, and waits for the branch's next push as before. The board's update isn't resumed: the board reads the branch at its next push.
- 2026-12-14: effects that need a session's agent go to its owner. A grant change (`lifecycle::follow_grants`), a sealed secret (`sealed::deliver`), a usage limit moved or dropped (`Hub::move_limit`, `Hub::drop_limit`) and a command run in the pod apart from the agent (`Hub::run_in_pod`, for a sub-session's workspace copy and a wait check's module) can be handled on any replica. Each is forwarded to the session's owner over the peer link (`Call::FollowGrants`, `Call::DeliverSealed`, `Call::MoveLimit`, `Call::DropLimit`, `Call::Run`). Those that only need the agent (`Hub::at_owner`) claim nothing when nobody owns the session, since no agent is linked anywhere then; a limit is claimed with the session, so it's loaded and changed. `room::check` decides which sessions are quiet from the stored live fields, as written above. Why a pod waits for room is read by every replica from its own watch of the pods (`room::say_why`), so the UIs following a session at its owner see it whichever replica holds the room job; the job holder records the event once per wait. Highlights and secret requests changed on one replica are pushed to the others' UIs by NOTIFY, as proposals are.
