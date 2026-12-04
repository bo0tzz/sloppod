# 32. Autopilot fills an account's windows with work from the graph

- Status: Accepted
- Date: 2026-12-04

## Context and Problem Statement

With short sessions ([#510](https://github.com/bo0tzz/sloppod/issues/510)) the owner starts a session for every piece of work, one click on a ready item of the work graph ([ADR 30](0030-work-items.md)). The coordinating session's token cost is gone, but the dispatching moved to the owner, so nothing moves while they're away, e.g. overnight. Picking the top ready item takes no judgement, so the runtime can do it without spending tokens, and items can already be marked ready to run unattended (ADR 30, [#542](https://github.com/bo0tzz/sloppod/issues/542)).

Subscription accounts are limited by a five-hour window and a weekly one ([Anthropic: usage limits](https://support.claude.com/en/articles/11647753-how-do-usage-and-length-limits-work)). Quota left unused when the weekly one resets is lost, and the night before is when it most often is. How should the runtime run work from the graph while the owner is away: how much, on what, how does it end, and how does a chain of dependent items get past its first link when each waits on the owner to approve and merge?

## Considered Options

- **The budget:** a token budget per run (from [#487](https://github.com/bo0tzz/sloppod/issues/487)'s figures), a number of sessions, or the account's windows until a time the owner picks.
- **Measuring how fast sessions spend:** in the runtime's memory, a usage history in Postgres, or the quota gauges the runtime exports to VictoriaMetrics (#487).
- **Dependent items:** start one stacked on its blocker's open, reviewed pull request (`propose_stack`), or approve autopilot's pull requests automatically so each link merges before the next starts.

## Decision Outcome

**The owner hands an account over until a time they pick, and the runtime fills its five-hour windows with sessions for ready unattended items.** The windows are the budget, measured as the run goes from the quota gauges in VictoriaMetrics, and autopilot's pull requests are approved automatically once they pass review.

- **Settings, per graph:** the account, the most sessions it runs at once (its slots), the model, and what each session starts with beyond what its item gives it (the repository, as clicking a ready item matches it, and `track` on the graph). They also hold the paths a pull request may not touch and still be approved without the owner (`docs/adr/` by default; [ADR 3](0003-proposals-and-trusted-executor.md)'s note of this date). Only the owner sets them and starts a run, as only they mark an item unattended: both decide what runs while they're away. No agent tool starts one.
- **A run** is the owner's start, with the time they want the account back. It starts right away; there's no scheduled start yet. A graph has at most one run going, and so does an account, since the run paces the account. A run is a row the runtime keeps (graph, account, start, end, when and why it stopped), so a restart picks it up, and every session it starts records the run.
- **What it starts:** while a slot is free and the window has room (below), the runtime starts a session for the first ready item marked unattended, wrapped-up items first (below), each by frontier rank. It's started the way clicking a ready item starts one, so it's linked to the item, which claims it, before the agent is up. It also gets:
  - the settings' model;
  - review `required` ([ADR 24](0024-automated-review-before-human-review.md)), whatever the owner's default;
  - a standing approval of its pull requests and stacks, with auto-merge (ADR 3), so a reviewed pull request merges once CI passes, its item is done, and what that item blocked comes onto the frontier for the next slot. That's how a chain of dependent items moves overnight;
  - a model grant naming only the run's account ([ADR 20](0020-switchable-inference-accounts.md)'s note of this date);
  - a first message from the item: its title, description and links, and that nobody is there to answer, so a decision only the owner can make is handed back (ADR 30's note on the unattended mark) rather than asked about.

  With no ready item marked unattended, it starts nothing, and looks again as the graph changes.
- **Slots.** A session holds one while it isn't parked. An autopilot session that has been idle for 5 minutes, with no turn, nothing queued and none of its commands running, is parked, whatever it waits for: a review, a merge, the owner's answer. News it has to act on wakes it ([ADR 25](0025-session-lifecycle.md)'s note on [#539](https://github.com/bo0tzz/sloppod/issues/539)) and it holds a slot again; one woken over the target isn't parked for it, it only delays the next start. So a question waiting overnight doesn't hold a slot. Giving up a slot doesn't give up the item: its link stays `open` while it's parked this way (ADR 30's note of this date), so the run doesn't start the item again while its session is due to wake and carry on.
- **The budget is the account's windows.** The five-hour window caps how fast quota is spent, so a night is a couple of windows however many sessions run. A window starts with the first message after the last one reset and lasts five hours, so with autopilot starting right away and each next window starting as the last resets, the boundaries are the current window's `resets_at` + 5 h·k (now + 5 h·k when none is running). The owner picks from them ("back by 02:40, one more window, or 07:40, two"); a time between two stops at the one before it. When one comes after the account's weekly reset, the picker says the windows past it spend the new week.
- **Filling a window, measured as it goes.** How fast a session spends isn't known ahead, so the runtime measures it from the quota gauges it exports (#487, `docs/deploy.md`), read back through `telemetry.metricsQuery`. Every minute it reads the five-hour window's utilization over the last 20 minutes and the sessions in a turn on the account over the same time: the rise over the average number in a turn is the rate per session. The target is what's left of the window over the time left in it, over that rate, capped by the slots. A run starts one session, and adds one at most every 10 minutes while under the target. Without a rate yet (a new window, nothing in a turn), it doesn't add past two. Without the query API, or when it fails, a run on a Claude or ChatGPT account starts nothing new; starting a run without one configured is refused.
- **Hitting the limit within the night costs nothing.** A window that runs out has its sessions wait for the reset ([#251](https://github.com/bo0tzz/sloppod/issues/251)), and the next window carries on with them.
- **The last window** is where unfinished work would carry on into the owner's own. In it, the run stops starting sessions once what's left of the window is less than its running sessions are expected to need: the rate per session, times how long the run's finished sessions took on average (earlier runs' when this one has none yet). Twenty minutes before the end, the run drains: it starts nothing more, whatever the account, and each of its sessions is told to wrap up. At the end, those still going have their turn stopped and are parked (ADR 25's note of this date). A run ends at its time, or once its last window has nothing to start and none of its sessions holds a slot.
- **Wrapping up** keeps the unattended mark. A session that's told to wrap up pushes its branch and calls `update_work` with `wrap_up` and a note of what's done and what's left (ADR 30's note of this date). That records, on the item, the note, the session and its branch, and removes the session's link. The note isn't written into the description, which would clear the mark. One parked at the end still linked to the item, with no pull request or proposal of its open for it, is wrapped up by the runtime, with its branch and no note; one whose pull request is open or in review is left as it is, since that's the work landing. The item is back on the frontier, shown as wrapped up with its branch. The run that wrapped it up doesn't start it again; the next run starts wrapped-up items first, and that session is told the branch, the note and the earlier session, whose history it can read (`sessions_read`); it works on its own branch, starting from the earlier one.
- **Endpoint models** ([#461](https://github.com/bo0tzz/sloppod/issues/461), ADR 20) have no windows: their budget is the virtual key's `maxBudget`, which LiteLLM enforces. A run on one fills its slots until it drains, 20 minutes before the time picked, with the same wrap-up at the end, and needs no metrics.
- **A way out, and a way to see it.** The owner can stop a run at any time: it starts nothing more, and they choose to let its sessions finish or wrap them up now (the notice, then parking 20 minutes later). The graph's page shows the run going, with its sessions and their items, and past runs with what each started, how each ended, and the items it wrapped up. The dashboard's digest of a run is [#137](https://github.com/bo0tzz/sloppod/issues/137)'s.
- **Suggesting a run.** When an account's weekly reset is near and a good part of its quota is left, the runtime suggests a run by the quota meter, with a one-click start: "`seven_day` resets tomorrow 09:00 with 45% left, and the windows before then could use about that much. Run autopilot tonight until 07:40?". The estimate comes from the rates measured in earlier runs; how near and how much are settings.

### Consequences

- Good: work moves while the owner is away, and quota that would lapse at the weekly reset is spent on it, without a coordinating session's tokens.
- Good: the owner decides everything that runs ahead of time, by marking items and starting a run, and gets the account back by the time they picked.
- Good: a chain of dependent items moves on as each link merges, and the owner comes back to merged, reviewed work rather than stacks to review.
- Bad: pull requests merge without the owner having read them; the review gate (ADR 24), CI and the paths left out are all that stand in between.
- Bad: autopilot on a subscription account needs the metrics stack (#487) deployed and its query API configured.
- Bad: the rate is measured, not known, so the last window can still overrun a little into the owner's own, or end with some of it unspent.

## More Information

- **Token budget:** dropped for the windows. The owner thinks in "until I want the account back", not in tokens, and the windows come from quotas the runtime already keeps (bo0tzz, 2026-12-04).
- **The rate in memory:** the runtime restarts during a night, so a rate kept in memory would start over each time.
- **A Postgres history of usage reports:** built and withdrawn on 2026-12-04 for the gauges (#487, step 4), which VictoriaMetrics already keeps, rather than keeping the same data twice.
- **Stacking dependent items** on their blockers' open pull requests: the owner would come back to stacks to review rather than merged work, and a rejected base would leave everything above it to rebuild.
- Open: a scheduled start ("from 22:00, until 07:40"); work for autopilot when nothing ready is marked unattended (reviews, flaky-test hunts, docs).

It's built in steps: settings, runs, slots and the standing approval first, with a fixed number of sessions and a hard end; then wrapping up; then pacing from the gauges; then the suggestion.
