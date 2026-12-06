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
