# 5. Sessions can be parked and woken

- Status: Accepted
- Date: 2026-10-26

## Context and Problem Statement

Some work has to wait for something outside the session, such as next week's version bumps or a PR landing. The session should be out of sight until then and come back by itself at the right moment, with its context intact.

## Decision Outcome

A session moves through the states `active → parked → woken → active` (or `done`).

- **Parking** keeps the session's workdir volume and transcript, snapshots work in progress to the runtime ([ADR 19](0019-repositories-from-runtime-mirrors.md)), frees the pod, and hides the session from the active board. The agent can propose parking itself, e.g. "park until the Renovate PRs for X land".
- **Wake conditions** can be:
  - a time
  - an event (a webhook, e.g. a PR opened or a release published)
  - activity on a linked object
  - a cheap check script run by the runtime on a schedule, without an LLM

  Conditions combine as "whichever comes first", plus a fallback timer, because webhooks miss events: GitHub sends no event for merge conflicts, for example.
- **Wake brief and triage:**
  - When parking, the agent writes a **wake brief**: what it is waiting for and what to check.
  - A wake first runs a small **triage** agent on the brief and the new event. Triage either re-parks the session with an updated brief or wakes the full session.
  - Waking a long transcript after the prompt cache has expired is expensive, so the full session wakes only when there's something to do.
- **Limits:** the number of wakes per session is capped, with backoff, to prevent loops.
- **Two wake primitives:** *wake the same session*, or *start a new session per trigger*, i.e. scheduled jobs.

### Consequences

- Good: deferred work doesn't clutter the active view, and comes back with its context.
- Good: re-parking after a look is cheap.
- Bad: triage adds a second agent path, and briefs can lose context the full transcript had.

## More Information

Prior art:

- Linear's snooze: "whichever comes first" between the time and new activity.
- Devin auto-resumes suspended sessions.
- Paseo has both schedules (a new agent per run) and heartbeats (the same agent).
- Claude Code's in-session cron has no catch-up for missed runs and expires after 7 days.

2026-10-27: the first slice, parking and waking by hand (#117). Parking suspends the session's Sandbox (agent-sandbox's `operatingMode: Suspended`), which ends the pod and keeps its volume, and the session's phase becomes `parked`; the runtime doesn't bring parked sessions back on startup. Waking, from the session menu or by sending the session a message, sets the Sandbox running again, and the agent resumes with `session/load` as after any restart; notices sent while it's parked wait in its queue. Parked sessions are listed apart from running ones. Wake conditions, wake briefs and triage are still to come.

2026-12-04: the first wake condition: news a parked session has to act on wakes it ([#539](https://github.com/bo0tzz/sloppod/issues/539)). Every notice the runtime sends a session says whether it asks the agent to act (a pull request's checks failing or a conflict, a review, a pull request to merge by hand, a proposal rejected, a question answered, a message from another session) or is information only (a merge, a proposal carried out, grants changed). The first kind wakes a parked session; the second waits for the agent's next turn as a riding note, as the note about seen highlights does, and wakes nothing. A session woken for news parks again 5 minutes after it has gone quiet, unless it raised something for the user or the user wrote to it. Parking a session once its pull request is up is so how it's closed out: the runtime, not the pod, watches the pull request, and the session comes back only when there's something to do. There's no separate state for it; docs/api.md has the details.

2026-12-06: the wake brief and triage are dropped ([ADR 35](0035-session-status.md)). In the runtime's events from 2026-12-05 and 2026-12-06, nearly every park was of finished work, and news woke a parked session three times, each for something it had to act on: there was nothing for triage to send back to sleep, and it would have added a second agent path for that. What the brief was also for, telling the user what a parked session waits for, is the status line the agent leaves as it goes quiet (ADR 35). The other wake conditions (a time, an event, a check) are unchanged and still to come.

2026-12-08: a time and a GitHub event wake a session ([#72](https://github.com/bo0tzz/sloppod/issues/72); agreed with bo0tzz on 2026-12-07). The agent sets a **wait** with `wait_for {reason, until?, events?}`: a reason shown to the user, a timer, and webhook events, each `{event, repo, filter?}`. Its conditions are alternatives, the first to fire ends it, and a session can hold several. Every wait has a timer, since webhooks get missed (GitHub sends none for a merge conflict, for one): 7 days without `until`, at least 10 minutes and at most 30 days away, all chart values. After `wait_for` the session parks once it's quiet for a minute; firing tells it as news it has to act on (#539), which wakes it. `stop_waiting` and `list_waits` go with it, and the user sees and can end a session's waits in the web UI. docs/api.md has the details. The decisions behind it:

- **Waits end only when they fire or are cleared** (`stop_waiting`, the user ending one, archiving by hand). News, messages and waking the session clear nothing: a session woken for something else while it waits still waits, and parks again by the same rule while it does. Only the user waking it by hand or writing to it keeps it up.
- **No cap on condition wakes**, in place of the cap with backoff above. A wait is one-shot, so every wake needs the agent to set a new wait: a loop is the agent choosing to wait again, each time, not the runtime waking it unasked. Each firing is counted on the session (`condition_wakes`, shown in the UI) and each wait is a `sloppod.session.wait` event and span, so a cap can come later if that data shows loops.
- **Filters are CEL**, with an existing implementation (the `cel` crate, cel-rust) rather than a matcher of our own (bo0tzz asked for an existing one). CEL rather than jq because CEL always terminates: these expressions are written by agents and evaluated in the runtime on every matching delivery, and the runtime also bounds each evaluation in time. One that doesn't compile is refused at `wait_for`.
- **Events come from the owner's GitHub App** (#204): only events it subscribes to, on repositories it's installed on and the session holds a grant for, and only from a delivery signed with that owner's App's webhook secret. Unlike what else watches GitHub, a wait takes a delivery's payload as what happened, since it's what the session is told; the signature is what vouches for it. Repositories without the App (an upstream project's releases, say) need a check, the next condition to come.

Activity on a linked object needs no condition of its own: news about the session's pull requests and proposals already wakes it (#539), and other objects are events. A check run by the runtime on a schedule followed the same day (below); the second primitive, a new session per trigger, is still to come.

2026-12-08: a check wakes a session too ([#72](https://github.com/bo0tzz/sloppod/issues/72); bo0tzz chose wasm on 2026-12-07). `wait_for` takes `check: {module, every, config?}`: a WebAssembly module of the session's, read from its workspace as the wait is set and kept in the database, that the runtime runs every `every` (at least 15 minutes, a chart value) through [Extism](https://extism.org) on wasmtime. The module's `check` gets `config` and says `{wake, note?}`; a run that says wake fires the wait, and three failing in a row end it with the error, as news the session has to act on. `wait_for` runs it once as it's set, so a broken module shows at once. docs/api.md has the details and docs/wait-checks.md the agent's side. The decisions behind it:

- **Wasm, over the alternatives.** A declarative HTTP check (a URL and a condition on its answer) covers a release or a health check, but not an answer that needs two requests, paging or parsing; growing it towards those is growing a language of our own. A job pod per run reuses what sessions already have, egress included, but costs a pod start every run and a scheduler of pods; most checks are a request or two. JavaScript embedded in the runtime is the same idea as wasm with a much larger surface to sandbox and no limits on memory to speak of. A wasm module runs in-process in milliseconds, with a memory cap and a timeout wasmtime enforces, imports only what it's given, and can be written in any language that compiles to it; Extism gives those modules a common calling convention and PDKs (JS through `extism-js`, Rust through `extism-pdk`) that agents can install through mise.
- **Egress through the authorizer.** Agent-written code runs in the process that holds the credentials, so a module reaches nothing but HTTP, and that only through the session's own egress decision ([ADR 11](0011-enforcement-at-the-pod-boundary.md)): the runtime puts its own functions in place of Extism's HTTP ones, so a module uses its PDK's ordinary HTTP API, and each request gets what the session's pod would get, credentials included, and is refused where the pod's would be. Extism's own HTTP isn't built. On top: https only, to public addresses, no redirects followed, a few requests a run and a bounded answer each. WASI is there, since the JS PDK needs it, but with no directories, environment, arguments or output, and no sleeping, which a timeout can't interrupt.
- **Bounds.** Each run has a timeout, a memory cap, and runs a few at a time; a module is refused if it's over 5 MB, uses wasm features beyond 2.0's but tail calls and extended constants (Extism turns GC on in wasmtime; refusing GC types keeps its heap out), or has tables without a maximum or whose maxima together are over a bound (Extism's limiter neither bounds a table without one nor counts tables against the memory cap). All but the module size and the table bound are chart values.
- **One-shot, like the rest.** A wait with a check is still one wait with a timer; the check is one more alternative in it, and the first to fire ends it.

A new session per trigger, the second primitive, is still to come.

2026-12-13: a deploy of sloppod wakes a session too (work item 01a25ffe, from session 86056eaa). A session that fixes sloppod often has to wait until its fix is live before acting on it; until now that took a `workflow_run` wait on the publish workflow, reading `.sloppod/runtime.json`, and a timer in case the rollout lagged. `wait_for` takes `deployed: {contains: <sha>}`: the wait fires once the runtime's build (`SLOPPOD_BUILD`, the one `runtime.json` names) has that commit in its history, which GitHub's compare API on the runtime's own repository (`SLOPPOD_SOURCE_REPO`, `bo0tzz/sloppod` by default) says, read with the owner's GitHub App's public read token. A build doesn't change while a runtime runs, so each replica asks about each open wait once: at startup, which is what a deploy is, and on its next tick for waits set since. One set when the build already has the commit isn't set at all: `wait_for` says so, rather than waking the session with a notice for what its reply already told it. During a rolling update a new replica can fire the wait while the session's pod is still linked to an old one, briefly; the pod reconnects as the old replica goes.

2026-12-13: a pull request's checks finishing wakes a session too (work item 01a25ffe, from session 86056eaa on 2026-12-10). `wait_for` takes `pull: {repo, number, checks?}`, for any pull request in a repository the session holds, and fires once every check run and commit status on its head commit has finished (`checks: "done"`), or at the first that fails (`"failed"`); the notice carries the head commit and each check's outcome. A push that moves the head has it follow the new head. docs/api.md has the details. This amends "activity on a linked object needs no condition of its own" above: news covers only the pull requests sloppod opened for the session, and sessions also fix or review others (Renovate's). The decisions behind it:

- **A condition of its own, not events.** A check suite is per workflow, so "every check finished" is no one webhook event: with events it took a CEL filter per workflow and the agent's own count of which had come, and agents polling `gh pr checks` instead read the wrong field and reported running checks as green. The runtime knows what finished; the agent shouldn't have to.
- **Deliveries prompt a read; the read decides.** The runtime reads the pull request's `statusCheckRollup` itself, as the session acts on the repository (ADR 29), at each delivery that may have changed it (a check suite, run or workflow run completing, a status, a push to the pull request) and every 5 minutes besides, since webhooks get missed. A delivery's payload says only that something changed; the read takes the head commit and every check afresh, which is also what follows a moved head.
- **No checks isn't green.** A head commit without any checks yet doesn't fire it, since CI may not have started; a repository without CI waits for the timer.
- **All passing has to hold a while.** GitHub publishes a workflow's checks only as it starts, so one read can show every check passed while another workflow's are still to appear. All passing fires the wait only once a read 2 minutes later still shows it; a failure fires it at once. Reads are ordered by when they started, on the database's clock, so a slow read of an old head can't fire the wait after a newer one followed a push. They run in a task of their own, a few at a time, so a slow GitHub doesn't hold up timers.
