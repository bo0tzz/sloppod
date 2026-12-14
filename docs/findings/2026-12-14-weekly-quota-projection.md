# The weekly quota projection against what happened (2026-12-14)

Whether the projection on sloppod: Spend (#892) of each account's weekly (`seven_day`) window at its reset holds up, from the gauges' history.
Work item: "Check the weekly quota projection against what happened, then decide on an alert and the UI meters".

## What there was to go by

The quota gauges go back to 2026-12-05 11:00 UTC, nine days, on two accounts of one owner:

| account | kind | windows seen |
|---|---|---|
| `01a17c9e-…` | Claude | the end of the week to Tue 12-08 06:00, and the week to Tue 12-15 06:00 |
| `01a17e10-…` | ChatGPT | three windows, two of them ended early (below) |

That is one full week's end on each account, not enough to tune thresholds, but enough to see how the series behaves.

## Answers

**Is the series noisy?**
No.
`sloppod.quota.utilization` comes in whole percents and only rises within a window: no dips, so the `clamp_min` in the day's pace never acted.
The series splits by `service.version` at each deploy, which `max by` joins.

**Is use steady enough for a straight line?**
Not over hours, but over a day mostly yes.
Use comes in bursts of about 2%/h while the owner works, and is flat at night and over much of a weekend: the Claude account rose 0.08 from Fri 12-11 14:00 to Sun 12-13 12:00, then 0.41 in the next 21 hours.
So the day's pace swings with that: on the Claude account it read 0.46 on Sunday at noon and 1.11 on Monday morning.
The week's pace is steadier, but see the next answer.

**Did the projection see the week run out?**
Yes, both times it did.

- Claude, the week to Tue 12-08 06:00: the account reached 100% on Mon 12-07 about 21:00, 9 hours before its reset, and stayed refused until it.
  From Sat 12-05 on, the week's pace read 1.00–1.07 and the day's 0.99–1.21.
  1.07 at that pace means running out about 11 hours early: close to what happened.
- Claude, the week from Tue 12-08: both paces read 2.5–3.3 from Tuesday afternoon on, and the window was at 99% by Thu 12-10 13:00, 4.7 days early.
- ChatGPT, the window to about Mon 12-14 20:00: both read 1.4–3.2 from Tue 12-08, and it was at 98% by Thu 12-10 19:00.

**What throws it off?**
The window ending when the provider didn't say it would.

- On Thu 12-10 at 14:00 the Claude account's weekly window went from 99% to 0, 4.7 days before its `resets_at`, which stayed the same.
  The runtime saw the limit lift (`sloppod.quota.unlimited`, `reported`) but recorded no `sloppod.quota.reset` for the weekly window, since it only marks a reset when `resets_at` passes.
  From then on, the week's pace divides the use since that reset by the time since the window's official start, and reads low (0.42–0.60 against the day's 0.23–0.46 over the weekend).
  The day's pace recovers a day after such a reset.
- The ChatGPT login's weekly window also ended early twice (Mon 12-07 20:30 at 57%, Thu 12-10 19:00 at 98%).
  Its `resets_at` isn't fixed either: it is set when a window starts and moved by up to 4.5 hours while the login was idle at 0–1% (Fri 12-11 to Sat 12-12), as if the window started anew on use.
  For it, `resets_at − 7 days` is only roughly when the window started.

Whether the two early ends on Thu 12-10 (five hours apart, on two providers) were the providers resetting limits or something else isn't in the telemetry.

Autopilot runs didn't stand out: the bursts above are the owner's sessions and runs together, and the projection treats them alike, which is what the question asks.

**Anything wrong with the queries?**
One thing, only at coarse steps.
At a 6-hour step, a range query's lookback reaches a previous deploy's series, and at a reset `max by` can take the old window's utilization with the new `resets_at`: the ChatGPT day's pace read 24 at Mon 12-07 23:00.
Grafana's step over a week is minutes, so the panel shouldn't show it, except for a step or so across a deploy at a reset.

## Should it go further?

**An alert: yes, for a run-out a day or more ahead.**
Both times a week ran out days early, both paces were well above 1 from the window's first day.
The week that ran out 9 hours early read about 1.05, which an alert shouldn't fire on, since a burn run before the reset (ADR 32's suggestions) does the same on purpose.
So: both paces above 1, and the day's pace running out at least a day before the reset, for an hour.
That would have fired on Tue 12-08 in the evening for the Claude account and on Wed 12-09 for the ChatGPT login, and not on the week before, though narrowly: on Sat 12-05 and Sun 12-06 the day's pace had the Claude account running out 19–21 hours before its reset.
A threshold much under a day would have fired there.
It must not count on the window's start: the week's pace is wrong after an early reset, and requiring the day's pace too keeps that from firing falsely (it only reads low).

**The UI's usage meters: later, and through the runtime.**
The meters show what's used now; "on course for N% at the reset" next to them is where the owner looks, but it should come from the runtime (one place that knows when a window really started, ADR 32's estimate) rather than a second calculation in the UI.
That also wants the runtime to notice a window that ended early (utilization falling while `resets_at` stays), which it doesn't today.

## Queries

The projections are the panels' own (charts/sloppod/dashboards/spend.json, "Weekly quota at its reset, projected"), run with `$owner` as `.*` over a 6-hour step.
The windows and their resets:

```
max by (sloppod.credential.id) (sloppod.quota.utilization{sloppod.quota.window="seven_day"})
max by (sloppod.credential.id) (sloppod.quota.resets_at{sloppod.quota.window="seven_day"})
sum by (event.name, sloppod.credential.id, sloppod.quota.window, sloppod.quota.why) (increase(sloppod.events{event.name=~"sloppod.quota.(reset|limited|unlimited)"}[1h])) > 0
```
