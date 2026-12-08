# 37. A work item's cost is estimated from its finished neighbours in the graph

- Status: Proposed
- Date: 2026-12-08

## Context and Problem Statement

Since [#487](https://github.com/bo0tzz/sloppod/issues/487), every session's agent exports what it spends, and the runtime stamps each export with the session, its kind, parent, model and the work items linked to it (`docs/deploy.md`, Telemetry). So every finished item ([ADR 30](0030-work-items.md)) now has a cost, and the runtime can estimate a new item's cost before work on it starts ([#565](https://github.com/bo0tzz/sloppod/issues/565)). Autopilot ([ADR 32](0032-graph-autopilot.md)) needs that most. Today it plans with one flat figure for every item: in its last window, a session is taken to need what the run's finished sessions spent on average, and the weekly suggestion charges each ready item that same average. The owner would also like to see, on the graph, what an item is likely to cost and what a finished one did cost.

The data is read back through the query API autopilot already uses (`telemetry.metricsQuery`, `crates/runtime/src/autopilot/pace.rs`). This ADR decides:

- what an item's cost is, and how items linked mid-session are counted;
- what counts as "similar", tested against the finished items;
- how an estimate is shown, and when there's too little data for one;
- where estimates are used first;
- the query, what it costs VictoriaMetrics, and what is cached.

### The data

These are the numbers from the deployment's VictoriaMetrics on 2026-12-08, joined with the work graph `sloppod` and the linked issues and pull requests on GitHub.

- **The span.** Claude Code's cost counter (`claude_code.cost.usage`) covers 2026-12-05 10:30 UTC to 2026-12-08 16:10 UTC, 3.2 days. It's the cumulative series first, and delta series stamped with `sloppod.temporality` from 2026-12-06 12:37 on. It covers 210 sessions and $1,380, in dollars at API list prices. 206 of the sessions were Opus. One sub-session spent $2.30. Review sessions run Codex on a ChatGPT login ([ADR 24](0024-automated-review-before-human-review.md)). They export token counts, not dollars, and their series carry no parent and no work item.
- **Links.** 110 sessions were linked to an item, and they spent 77% of the dollars. Only one was linked to more than one item. 12 were linked partway through. Before the link, those 12 spent $25.8 of their $88.9 (29%) with no `sloppod.work_items` on it.
- **Finished items.** 93 items are done and have every linked session's whole life in the data (each session's first reading is at least 30 minutes after the data starts). 92 of them had a single session. In dollars per item: median $4.79, quartiles $2.43 and $11.49, 90th percentile $17.09, maximum $247.55. The five dearest took 39% of the total.
- **In window.** On the owner's Claude account, four five-hour windows of the delta period rose 60%, 44%, 37% and 100% (it hit the limit) while its sessions spent $61.5, $53.1, $45.5 and $108.3. That's about 0.8–1.0% of a window per dollar, the owner's own use outside sloppod included. So a typical item takes about 4–5% of a window, one in ten more than 15%, and the dearest took two and a half windows.

## Decision Outcome

### What an item costs

- **In dollars, by Claude Code's cost counter.** Pacing already reads this unit, and it already weighs the token types against each other: a cached input token costs a tenth of a fresh one, and an output token five times one. A raw token count would rank work by how much it re-reads, not by what it uses of a window. A share of a window isn't stored. It depends on the account, and a dollar's share of a window changes as the account's fit does (ADR 32, the note of 2026-12-05 on pacing by spend). Where a share is shown, it's worked out from the stored dollars with that account's fit at the time it's shown.
- **Its sessions, by the runtime's own links, not by the stamped label.** An item's cost is what every session ever linked to it spent, abandoned links included, since that spend went on the item too. It's read by `sloppod.session.id`, using the links in Postgres. That way a session linked partway through counts in full. Read by `sloppod.work_items`, it would lose the 29% those sessions spent before the link. A session linked to n items counts 1/n towards each; that was one session in 110. The label stays on the exports, because dashboards group by it.
- **Sub-sessions count towards their parent's item** (by `sloppod.session.parent`, any depth), unless they are linked to an item of their own. Fanning out is part of the work's cost. There's only one in the data.
- **Review rounds aren't in the dollar figure.** They spend another account, in tokens, and nothing in their telemetry ties them to the item. The proposal they reviewed does, so a later change can add their tokens as a second figure if review turns out to be a large share. Today it's not worth a second unit.
- **Only Claude Code's spend has a dollar figure.** A Codex work session exports tokens only (`codex.turn.token_usage`). An item worked on by one gets no cost, and isn't a neighbour to others (below). If ChatGPT accounts come to do a real share of the work, their tokens can be priced the way LiteLLM prices endpoint models.
- **Final once the item is done and its sessions have settled.** That's when no more spend can come. An item counts only if every one of its sessions has its whole life in the store. One that started before the telemetry, or before the store's retention, gets no cost, and isn't used as a neighbour.

### What counts as similar

**Its nearest ancestor in the graph.** The neighbours are the costed items under the nearest ancestor (parent, grandparent, and so on) that has at least 3 of them. Without one, the neighbours are all the graph's costed items. The estimate is their median.

Each candidate was tried on the 93 finished items, leaving each one out and estimating it from the rest. Columns:

- "Covers": the share of items for which the candidate finds at least 3 neighbours.
- "Off by": the median factor between the actual cost and the estimate.
- "Within 2×": the share of items whose actual cost is within a factor of 2 of the estimate.
- "Global, same items": how far the median of all other items is off on the same items, for comparison.

| Candidate | Covers | Off by | Within 2× | Global, same items |
| --- | --- | --- | --- | --- |
| All finished items (global median) | 100% | 2.18× | 47% | 2.18× |
| Flat mean, as autopilot's need is today | 100% | 2.53× | 38% | 2.18× |
| Same parent | 61% | 1.72× | 61% | 2.11× |
| **Nearest ancestor with ≥3, else global** | 100% | **1.69×** | **59%** | 2.18× |
| Nearest ancestor with ≥3, else global, their mean (for sums, below) | 100% | 1.72× | 53% | 2.18× |
| Marked unattended or not | 100% | 2.09× | 45% | 2.18× |
| Design or build (title says ADR, spike, research, measure…) | 100% | 2.14× | 47% | 2.18× |
| Labels of the linked issue | 17% | 2.83× | 25% | 2.75× |
| Description size (10 nearest by length) | 100% | 2.54× | 37% | 2.18× |
| Text similarity (top 5 by TF-IDF over title and description, cosine > 0.15) | 42% | 1.65× | 67% | 1.84× |
| Diff size of the merged PR (known only afterwards) | 92% | 1.67× | 63% | 2.10× |

76 of the 93 items get their estimate from an ancestor and 17 from the whole graph. With 3–4 neighbours, the estimate was off by 1.24× (16 items). With 5–9 it was off by 1.70× (38), with 10 or more by 1.63× (22), and from the whole graph by 2.37× (17).

Why not the others:

- **Text similarity mostly finds siblings.** For 36 of the 39 items where it found neighbours, they included one under the same parent. On those 39 items, the ancestor did better (1.42× against 1.65×). Used where the ancestor finds nothing, it changes nothing (1.69× either way). It would also need an embeddings endpoint or a text index for items. The TF-IDF here stands in for the embeddings sessions_search uses, which cover session histories, not items.
- **Description size predicts nothing.** Its rank correlation with cost is 0.15, and its estimate is worse than the global median. How long an item's description is depends on who groomed it, not on how big the work is.
- **Diff size tracks cost** (rank correlation 0.58), but it's known only once the work is done. It can explain an actual cost, not estimate one.
- **Labels:** only 17 of the 93 items link an issue at all, and on those the labels predicted worse than the global median.
- **Tags** ([ADR 31](0031-tags.md)) are on sessions, not items, so an item has none before its first session starts.
- **Model:** there's nothing to compare yet, with 206 of 210 sessions on Opus. When an account's sessions run on more than one model, the neighbours are those on the model in question, once there are enough of them. Until then the model isn't a criterion.
- **Unattended, and design against build,** barely move the error. Design items do cost less (median $3.55 against $4.90), but not reliably enough to split on.

The ancestor is the simplest of the useful candidates. It needs no new data, since the graph's structure is already what groups work by kind and scope. It's what the owner reads anyway when grooming ("the other autopilot fixes each took a session's worth").

### How it's shown, and when it isn't

- **A typical figure and the neighbours' spread, with where they come from:** "≈ 5% of a window; half of the 8 items under *Autopilot paces runs well* took 2–12%". The figure is the neighbours' median. The range is their quartiles, which describe the neighbours; it's not a promise about this item. That's why it reads "half of … took", not "will take". On the data, an item's actual cost fell within its neighbours' quartiles 33% of the time, and at or below their upper quartile 62% of the time: few neighbours give a narrow range. The share of a window uses the account the graph's runs go on, or the owner's first Claude account. Without a fit for that account, it's shown in dollars.
- **A done item shows its actual cost** beside where its estimate was, so the owner can see how good the estimates are.
- **Too little data: no estimate.** Fewer than 10 costed items in the graph means no estimate at all, only "no estimate yet". Below that, the global median is a guess in disguise. A done item whose sessions ran on Codex, or whose sessions aren't all in the store, has no actual cost and shows none; an open or ready item has no actual cost yet, but still shows its estimate when the graph has enough data. An item never shows an actual cost until it's final.
- **For sums, the mean, not the median.** Cost is skewed: across the 93 items, the sum of their neighbours' medians came to $572 against an actual $928, while the sum of their means came to $966. So a figure that adds items up uses each item's neighbours' mean: the weekly suggestion's cap on ready items, and what a run's sessions need in the last window. A single item's figure shows the median. Per item, the mean is nearly as close as the median (off by 1.72× against 1.69×, 53% within a factor of 2 against 59%), but it runs high: the typical item cost 0.84× its neighbours' mean.

### Where it's used, in order

1. **The work graph.** Done items show their actual cost, and ready and open items their estimate. This comes first because it acts on nothing. It lets the owner judge the estimates before anything depends on them, and the costs it records are what everything after it reads.
2. **Autopilot.** Two parts:
   - The flat figures become per-item ones. In the last window, what a session needs is its item's estimate (neighbours' mean) rather than the mean of the run's finished sessions. The weekly suggestion's ready-items cap sums the estimates of the ready items rather than charging each the flat average. On the data, per item, the flat mean is off by 2.53× (38% within a factor of 2) and the neighbours' mean by 1.72× (53%); over all 93 items, the neighbours' means summed to $966 against an actual $928.
   - In the last window, a run starts the first ready item whose estimate fits what's left, rather than none at all when the next in rank doesn't fit.

   This is second because it acts on the estimates, so it waits until the graph has shown them for a while.
3. **Starting a session for an item.** The new-session page shows the item's estimate. It's the same figure as on the graph, where the decision to spend is made.
4. **Choosing a model: later.** It needs costs on more than one model, which the data doesn't have. It comes once an account has, say, 10 costed items on a second model. Then the estimate for each model shows next to how often its work merged.

### The query, and caching

- **One query per item, when its cost becomes final.** It's the reader pacing already has (`Query::spent` in `pace.rs`), narrowed to the item's sessions and their sub-sessions by a `sloppod.session.id=~"…"` selector, from the first session's start to the last one's settling. Reusing it means the deltas, the older cumulative series, resets, and both spellings of the names are handled in one place. The result goes into Postgres, one row per item: its dollars, the sessions it counted, and when it was read.
- **Estimates are computed from those rows, not from VictoriaMetrics.** Reading the graph, the frontier or the new-session page makes no metrics query. The neighbours' median, mean and quartiles come from the costed items under each ancestor. That's at most a few hundred rows per graph, cheap enough to work out as the graph is read; it doesn't need a cache of its own.
- **Backfill:** at start, items done since the telemetry began with no row yet are read, a few at a time, so a restart or a new deployment fills in without a burst.
- **What it costs VictoriaMetrics:** little, at this scale. Every session's total over the 12 days touched 2,090 series in 337 ms cold, and 6,255 series (cumulative and delta, every label set) in under 10 ms once VictoriaMetrics' rollup cache was warm. One item's sessions touched 18 series in 1 ms with the cache off. Each session has about 4 series of the counter, so even a fleet of thousands of sessions reads in well under a second, once per item.
- **Retention:** a cost that's recorded no longer depends on the metrics store keeping its data. Only an item that finishes while the store is down or has dropped its data goes uncosted.

### Consequences

- Good: autopilot plans with a figure per item: on the data, its neighbours' mean is off by 1.72× per item where the flat average is off by 2.53×, and adds up to within 4% of the actual total.
- Good: the owner sees what work costs, by item and by part of the graph, without opening a dashboard.
- Good: no new data source, and nothing at read time. One small query per finished item, from a reader that exists, into one table.
- Bad: the estimate is rough. Only 59% of items fall within a factor of two of it, and a few items take most of the spend; none of the candidates saw the $248 item coming. It's for planning in aggregate, not a quote.
- Bad: it rests on 3.2 days of data, one owner, one graph and one model. The numbers above should be checked again once there's a month of it. The build item does that before autopilot uses the estimates.
- Bad: reviews, and work done by Codex, aren't in the figure yet.

## More Information

Considered and not chosen:

- **The runtime keeps its own running total per session** as it forwards each export, rather than reading VictoriaMetrics back. The runtime decodes every export already to stamp it, so it could add up the cost counter as it goes, with no dependency on the store or its retention. But it would be a second copy of what VictoriaMetrics holds, written to Postgres every minute per session, with its own delta and cumulative handling. ADR 32 kept usage history out of Postgres for the same reason (its note of 2026-12-05 on the suggestion). A run on a Claude account needs the query API anyway. Reading it once per finished item gets the same figure for a fraction of the writes.
- **A model fitted over several features** (ancestor, size, kind, text). With 93 items, it would fit the noise. The ancestor alone is already the best before-the-fact candidate, and the others barely add to it.
- **Showing a calibrated range**, the factor that held 80% of past items around their estimates (2.8× on the data), around the median. It would be an honest prediction interval, but on the data it's so wide that it says little ("2–14%"). The neighbours' own quartiles say more about the work they come from. It can come back once there's more data.
