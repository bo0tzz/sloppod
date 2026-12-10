# Autopilot's pacing against what happened (2026-12-06)

What the recorded pacing decisions (`sloppod.autopilot.paced`, #632) show, checked against the account's five-hour
window and Claude Code's cost counter.
Work item: "Evaluate autopilot's pacing against what actually happened".

## What there was to go by

The decisions were first recorded on 2026-12-06 at about 09:00 UTC.
By 19:00 there were two runs on one Claude account
(`01a17c9e-…`), 350 passes in all:

| run | kind | passes | from – to (UTC) | sessions started | ended |
|---|---|---|---|---|---|
| `…90d2` | aimed | 143 | 12:18 – 14:37 | 4 | `done` (its target landed) |
| `…ffe3` | graph | 207 | 15:39 – 19:00 | 7 | still going |

That is one day, not the several days the item asked for.
The run passed through two full windows (08:10–13:10 and
13:10–18:10) and the start of a third.
The numbers below are good enough to find defects, but not to tune constants.

## Answers

**Is the rate believable?**
Yes.
Over 256 passes paced by spend, the rate per session was p50 6.3%/h, p90 10.5%/h,
max 15.5%/h.
No pass came near 50%/h.
The 126% of 2026-12-05 came before the records and was fixed separately (the
fallback divided by sessions in a turn).
That fallback (`rate_by = slots`) never paced a pass: whenever the rate by spend
was missing, no slot was held, so the fallback had nothing to go on either.
The live rate agrees with what finished
sessions used: they spent $1–2.8 each over about 0.3 slot-hours, which works out to about 5–9%/h.
A session's first
10–15 minutes read high, though: at 14:29 the rate was 15.5%/h from $2.39 over 0.17 slot-hours, against 5.2%/h for
finished sessions (`need` / `held_hours` = 0.016 / 0.31).
See defect 2.

**Does the fit hold?**
Yes, it overestimates by about 10%.
The fit was refitted 12 times and never returned None, and
there was no `spend_error`.
Over 227 overlapping 30-minute spans inside one window, the predicted rise
(`per_dollar × (spent + others_spent) + baseline × 0.5`) summed to 11.15 against an actual rise of 10.20.
Over the whole
13:10–18:10 window, $67.5 was spent on the account.
That predicts 0.69 (×0.0092, plus 5 h of baseline), and the window
ended at 0.59.
`per_dollar` drifted from 0.0121 to 0.0092 and `baseline` from 0.4%/h to 1.4%/h.
The fit covered only
15.6–18.6 h, because spend has carried its account (and come as deltas) only for about that long.

**Is `need` close to what finished sessions used?**
Yes, by construction: it is their mean spend times `per_dollar`.
Later sessions matched it.
`need` was 1.2–2.4% during run `…ffe3`, and its sessions came to 1.4–2.6%.
At the start of
run `…90d2` it was 0.2%, from a single session that spent about $0.20.
That is a small-sample artefact, but it only
matters in a run's last window, and neither run reached one.

**Did the target and waiting reasons lead to good outcomes?**
Pacing seldom decided anything.
The waiting reasons were:

| reason | passes | share |
|---|---|---|
| nothing ready | 121 | 35% |
| none (most were nothing ready, before #671 recorded it) | 77 | 22% |
| `add_every` | 95 | 27% |
| `room` | 31 | 9% |
| `slots_full` | 26 | 7% |
| `limited` | 0 | 0% |

The account never hit its limit.
Both full windows ended with about a third unused (0.68 and 0.59).
That was mostly
because nothing was ready, not because of pacing: run `…ffe3` waited on items held by the owner for 2 of its 3.3 hours.
All 31 `room` passes came from defect 1, and some of them are wrong.

**Does `others` match the account's use outside the run?**
It does as a rate at the moment it's read.
From 14:38 to
15:39 no run was going, and the window rose 21.5%/h, against `others` = 20%/h at 14:37.
But `decide` multiplies it by
the hours left in the window, and within one window `others` ranged from 1.2%/h to 37%/h (p50 1.4%, p90 18.6%).
The
account's other sessions come in bursts.

## Defects

1. **`others` projects the last 30 minutes over the whole window.**
   The window reset at 13:10:34.
   `used` was 0.00, the
   rate 8.6%/h, and `others` 19.6%/h: $8.55 of other sessions' spend in the last 30 minutes, ×0.0110, plus the baseline.
   `decide` counted 0.196 × 5 h = 0.98 of the window as taken by others, which gave target 0 (`room`).
   Ten minutes later
   it read 30.7%/h, which projects to 1.5 windows.
   Over the window, other use actually took about 0.55 (≈11%/h:
   $53 × 0.0092 plus the baseline), and the window ended at 0.59.
   A fresh window was refused at 1% used.
   Measuring the
   other sessions' spend over a longer span (a five-hour window's worth) for the projection would have given about
   11%/h, and target 1.
2. **A session's first minutes set the rate.**
   `per_slot` counts as soon as slot time reaches 10 minutes, and a
   session's start (reading context) spends fastest.
   At 14:29: 15.5%/h, against 5.2%/h for finished sessions.
   Together
   with defect 1 this gave target 0 again (`room`, 14:29–14:37).
   Until enough slot time is measured, the rate could be
   blended with the finished sessions' average (`need` / `held_hours`).
3. **No slot held means no target.**
   When fewer than 10 slot-minutes fall in the last 30 minutes, the rate is None.
   The
   target goes away with it, and the run may start sessions again (up to `UNMEASURED_MOST`).
   At 13:28 the run read
   "room for 0", and at 13:29 it was free to start, with nothing new measured.
   Nothing was ready, so it did no harm here.
   Keeping the last rate, or the finished sessions' average, when no slot is held would close this.

## Queries

The passes, from VictoriaLogs (one JSON line each, tabulated with `jq`/`node`):

```
_msg:="sloppod.autopilot.paced"
  | fields _time, sloppod.autopilot.run.id, sloppod.pace.waiting_for, sloppod.pace.rate_by, sloppod.pace.used,
           sloppod.pace.resets_at, sloppod.pace.rate, sloppod.pace.others, sloppod.pace.need, sloppod.pace.need_from,
           sloppod.pace.target, sloppod.pace.taken, sloppod.pace.spent, sloppod.pace.others_spent,
           sloppod.pace.slot_hours, sloppod.pace.per_slot, sloppod.pace.held_hours, sloppod.pace.fit.*
  | sort by (_time)
```

Runs and their passes: `_msg:="sloppod.autopilot.paced" | stats by (sloppod.autopilot.run.id) count(), min(_time), max(_time)`.

The fit's check pairs each pass with the one 30 minutes before it in the same window (same `resets_at`): actual is
`used` − `used` then, and predicted is `fit.per_dollar × (spent + others_spent) + fit.baseline × 0.5`.

From VictoriaMetrics, the window's readings and the spend in it, by session:

```
max(sloppod.quota.utilization{sloppod.credential.id="<account>", sloppod.quota.window="five_hour"})
sum by (sloppod.session.id) (sum_over_time(claude_code.cost.usage{sloppod.temporality="delta", sloppod.credential.id="<account>"}[5h]))
```

## What would catch this again

A panel per run: `sloppod.autopilot.others × hours left` beside `1 − utilization`, and the count of `room` passes beside
the utilization the window ended at.
A run waiting on `room` in a window that ends well under its limit is this defect.
