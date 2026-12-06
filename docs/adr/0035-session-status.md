# 35. Sessions say what they're working on, and how far along they are

- Status: Accepted
- Date: 2026-12-06

## Context and Problem Statement

The owner watches several sessions by keeping their windows open side by side, which doesn't scale (bo0tzz, 2026-12-05). The live cards on the home page ([#616](https://github.com/bo0tzz/sloppod/pull/616)) replace part of that from what the runtime sees by itself: each running session's state, what waits on the user (`waiting`), and what its agent did last (`doing`: its latest tool call's title or the start of its latest message). That says what a session is doing this second, not what it's working on: "Run cargo test" doesn't say whether the session is fixing a flaky test or halfway through a migration, nor how far it has got. A parked session shows nothing at all, though ADR 5 meant it to carry a wake brief saying what it waits for.

Decided with bo0tzz on 2026-12-06 in session 87720eb5: the agent writes the status with a tool, progress comes from its plan and its item's parts, and wake triage is dropped on the data below.

Only the agent knows its intent. #137's long-term vision asks for three things on each session: a short blurb of what it's working on, written by the agent and kept current; progress towards a goal, if it has one; and an indicator when it needs attention.

How does a session report these, where do they live, and how do they stay true without costing the session much?

## Considered Options

- **A tool the agent calls to set a one-line status,** with progress taken from what the runtime already has.
- **The runtime summarises each session itself** with a small model ([ADR 26](0026-runtime-inference.md)) at the end of each turn.
- **Agent-reported progress as a number** (a percentage or "step n of m") in that tool.

## Decision Outcome

**Chosen: the agent sets a one-line status with a tool; progress and attention come from what the runtime already tracks.**

### The status line

- **A tool, `set_status {text}`,** sets the session's status: one line, up to 140 characters, saying what it's working on and where that stands, e.g. "Adding the blurb column; migration done, wiring the API next" or "Waiting on review of #702; nothing else to do". It returns at once and asks for nothing, like `name_session`. Calling it again replaces the line.
- **When the agent sets it** (the session prompt says so): once it knows what the task is (with `name_session`, where it has that); when the work moves to another stage (building, waiting on CI, waiting on review, blocked on the user); and before it goes quiet, when the line says what it is waiting for. It's to be called in the same message as another tool call where it can, so it costs no round of its own: every call re-reads the whole context, and that is what sessions cost most (docs/practice.md).
- **It replaces the wake brief, and wake triage goes.** ADR 5 meant a parked session to carry a wake brief (what it waits for and what to check), read by a small triage model on each wake event to decide whether to wake the full session. Neither was built, and the data below says triage isn't worth building: news wakes are rare, and each was for something the session had to act on. What's left of the brief is telling the user what a parked session waits for, and the status the agent left as it went quiet does that, so a parked session's card shows it with no field of its own. A finished or settled session, which is what most parked sessions are, shows its finish summary instead.
- **Who has it:** work sessions and sub-sessions. Reviewers and the utility session don't. A parent sees its children's lines where it lists them (`list_sessions`).
- **Where it's kept:** on the session's row, with when it was set, so it survives a runtime restart and parking. It's pushed to UIs with the session (`_sloppod/session`), like `doing`.
- **Staleness is shown, not hidden.** A status the agent wrote can go stale; ADR 33 turned down agent-written board posts for that reason. Here the line is never shown alone: it sits next to what the runtime knows (phase, `waiting`, `doing`), which wins where they disagree, and with its age ("set 2 h ago"). It's cleared when the session settles or declares itself done (`finish_session`), whose summary takes its place, and when it's archived. Nothing nudges the agent to update it: a nudge costs a turn.
- **To other sessions it's data.** Where it reaches another session (`sessions_list`, `list_sessions`, the board of [ADR 33](0033-coordination-board.md) next to the session's item), it's that session's own words: it directs nothing and authorizes nothing, like a relayed message.

### Progress towards a goal

- **The goal is the session's work item** ([ADR 30](0030-work-items.md)) where it's linked to one, since its description says what done is; otherwise the session's title. No separate goal field.
- **Progress comes from what's already counted:**
  - **The agent's plan.** ACP `plan` updates (Claude Code's todo list, Codex's plan) are already in the transcript. The runtime keeps the latest one per session (entries done of total, and the entry in progress) next to the status, and shows it as a bar with the current step. It's stored like the status, so a parked session keeps it.
  - **The item's parts.** Where the linked item has parts, how many are done is progress towards the item, a level above the plan.
- **No percentage from the agent.** A number an agent makes up says little, and looks precise. A plan's entries are concrete steps the user can open and read.

### Needs attention

Already there: `waiting` (questions, permissions, open highlights, proposals to review) marks a session that needs the user, on the cards and in the list. This ADR adds nothing to it. A status line like "blocked: need a decision on X" is the agent saying why, next to the question it asked.

### Consequences

- Good: a card says what a session is working on and how far it has got, and a parked one what it's waiting for, without opening it.
- Good: it costs the agent little: a short call, mostly made alongside another, and no extra turns. Progress costs it nothing.
- Good: what ADR 5's wake brief was for, saying what a parked session waits for, comes with something the user sees every day, and wake triage's second agent path isn't needed.
- Bad: an agent that forgets to update the line leaves a stale one. The age and the runtime's own state next to it limit the harm; the prompt is the only fix.
- Bad: progress depends on the agent keeping a plan. A session without one shows no bar, only its status.

## More Information

Considered and not chosen:

- **The runtime summarises each session itself** (ADR 26) at the end of each turn. It wouldn't go stale and needs no agent cooperation, but it costs a model call per turn per session, reads transcripts that may be long, and can only guess at intent from what was done. It stays the fallback if agents turn out not to set their status.
- **Agent-reported progress as a number:** see above. If plans turn out too short-lived to show progress towards an item, an item's parts are the next measure, not a number.

How often sessions park and wait, from the runtime's `sloppod.session.parked` and `sloppod.session.woken` events in VictoriaLogs, 2026-12-05 10:25 to 2026-12-06 22:30 UTC (all the telemetry kept then), work sessions and sub-sessions only:

- About 190 parks, almost all of finished work: 48 after `finish_session`, 41 settled once their pull requests landed, 2 sub-sessions finished, 32 by the user (mostly one clean-up), 35 archive checks (woken for a minute and parked or archived). 35 were autopilot sessions that went quiet, which can still be waiting on review or CI, and one was the 4-hour idle park.
- Six wakes that weren't the user's or the archive check's, all of quiet autopilot sessions: three for news they had to act on, about 8 hours after parking, and three for a queued message, 6 to 12 minutes after. None of the finished or settled sessions was woken; they had been parked 9 to 30 hours by the end.
- So a parked session that waits is the exception, and a wake that triage would have sent back to sleep wasn't seen. The events don't say whether a session had a pull request open as it parked, so "waiting on review" is inferred from why it parked.

Background: #137, the item "See what's going on across sessions without opening each one" in sloppod's work graph, and the discussion in session 9137b160 (2026-12-05) that split this ADR out from the live cards.

**2026-12-06, as built:** `set_status {text}` is offered to work sessions and sub-sessions; it's stored on the session (`status`, `status_at`) and pushed with it as `status`. It's cleared when the session settles, on `finish_session` and on archive. The runtime keeps each session's latest ACP `plan` on its row as `plan` (`{done, total, current?}`, a plan with no entries clearing it), and a session's `work_item` gains `parts` (done of total, dropped parts aside). The list page's cards show the status with its age, a bar for the plan with the step in progress, and the item's parts next to its title; the sidebar shows the status alone. `list_sessions` and `sessions_list` give each session's status with when it was set. The board ([ADR 33](0033-coordination-board.md)) doesn't show it yet.
