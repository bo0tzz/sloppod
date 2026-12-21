# 37. A work item's cost is estimated from similar finished work, by the graph and by a model

- Status: Accepted
- Date: 2026-12-08

## Context and Problem Statement

Since [#487](https://github.com/bo0tzz/sloppod/issues/487), every session's agent exports what it spends, and the runtime stamps each export with the session, its kind, parent, model and the work items linked to it (`docs/deploy.md`, Telemetry). So every finished item ([ADR 30](0030-work-items.md)) now has a cost, and the runtime can estimate a new item's cost before work on it starts ([#565](https://github.com/bo0tzz/sloppod/issues/565)). Autopilot ([ADR 32](0032-graph-autopilot.md)) needs that most. Today it plans with one flat figure for every item: in its last window, a session is taken to need what the run's finished sessions spent on average, and the weekly suggestion charges each ready item that same average. The owner would also like to see, on the graph, what an item is likely to cost and what a finished one did cost.

The data is read back through the query API autopilot already uses (`telemetry.metricsQuery`, `crates/runtime/src/autopilot/pace.rs`). This ADR decides:

- what an item's cost is, and how items linked mid-session are counted;
- what counts as "similar", and how the estimate is made from it, tested against the finished items;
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
- **Its sessions, by the runtime's own links, not by the stamped label.** An item's cost is what every session ever linked to it spent, abandoned links included, since that spend went on the item too. Unlinking a session (handing the item back, `wrap_up`) releases its claim on the item, but not the spend it already put into it. Removing a link deletes its row, so the runtime keeps which sessions were ever linked to which items in a relation of its own: a row is added when a session link is made, and kept when it's removed. It goes only when the item or the session is deleted. Spend is read by `sloppod.session.id`, using that relation. That way a session linked partway through counts in full. Read by `sloppod.work_items`, it would lose the 29% those sessions spent before the link. A session linked to n items counts 1/n towards each; that was one session in 110. The label stays on the exports, because dashboards group by it.
- **Sub-sessions count towards their parent's item** (by `sloppod.session.parent`, any depth), unless they are linked to an item of their own. Fanning out is part of the work's cost. There's only one in the data.
- **Review rounds aren't in the dollar figure.** They spend another account, in tokens, and nothing in their telemetry ties them to the item. The proposal they reviewed does, so a later change can add their tokens as a second figure if review turns out to be a large share. Today it's not worth a second unit.
- **Only Claude Code's spend has a dollar figure.** A Codex work session exports tokens only (`codex.turn.token_usage`). An item worked on by one gets no cost, and isn't a neighbour to others (below). If ChatGPT accounts come to do a real share of the work, their tokens can be priced the way LiteLLM prices endpoint models.
- **Shown once the item is done and its sessions have settled, and kept up to date after.** Settling doesn't end a session's spend: a settled session that's woken (ADR 25's note of 2026-12-04), or a reported sub-session given more work (ADR 30), spends again. So the cost isn't frozen. It's kept per session, and an item's cost is worked out from its sessions' costs whenever it's read (below). An item counts only if every one of its sessions has its whole life in the store. One that started before the telemetry, or before the store's retention, gets no cost, and isn't used as a neighbour.

### How an item's cost is estimated

**Two estimates, averaged** (bo0tzz, 2026-12-08, from the comparison below). The estimate is the geometric mean of these two:

- **The graph's:** the median cost of the costed items under the item's nearest ancestor (parent, grandparent, and so on) that has at least 3 of them. Without one, it's the median of all the graph's costed items.
- **A model's:** a model reads the item and finished items with their costs, and estimates it. The anchors are up to 10 costed items under the same ancestor, the ones whose text is closest to the item's first, then 8 others spread across the range of costs, for scale. Each anchor is its title, where it sits in the graph, the start of its description and its cost. The model gives a figure in dollars. That figure is multiplied by the median ratio of actual cost to the model's estimate over the costed items, because the model overestimates consistently: on the data the factor was 0.66.

Without a model, or when its call fails, the graph's estimate stands alone.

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
| Nearest ancestor with ≥3, else global (the graph's estimate) | 100% | 1.69× | 59% | 2.18× |
| The same, their mean (for sums, below) | 100% | 1.72× | 53% | 2.18× |
| Marked unattended or not | 100% | 2.09× | 45% | 2.18× |
| Design or build (title says ADR, spike, research, measure…) | 100% | 2.14× | 47% | 2.18× |
| Labels of the linked issue | 17% | 2.83× | 25% | 2.75× |
| Description size (10 nearest by length) | 100% | 2.54× | 37% | 2.18× |
| Text similarity (top 5 by TF-IDF over title and description, cosine > 0.15) | 42% | 1.65× | 67% | 1.84× |
| Diff size of the merged PR (known only afterwards) | 92% | 1.67× | 63% | 2.10× |
| Sonnet 5.5, anchored as above, as it answers | 100% | 1.75× | 58% | 2.18× |
| Sonnet 5.5, 16 anchors for scale only | 100% | 1.86× | 56% | 2.18× |
| Haiku 4.5, anchored as above, as it answers | 100% | 1.67× | 61% | 2.18× |
| Sonnet 5.5, anchored, corrected by the factor | 100% | 1.55× | 70% | 2.18× |
| Sonnet 5.5, 16 anchors for scale only, corrected | 100% | 1.53× | 67% | 2.18× |
| Haiku 4.5, anchored, corrected | 100% | 1.59× | 66% | 2.18× |
| **Corrected Sonnet and the graph's, averaged (chosen)** | 100% | **1.46×** | **68%** | 2.18× |

How the chosen estimate compares:

- **It ranks items better than the graph alone.** The rank correlation with the actual cost is 0.69 for the chosen estimate and 0.73 for Sonnet's, against 0.40 for the graph's. The model tells the bigger items under an ancestor from the smaller ones, which a median of the ancestor's items can't.
- **The model needs the correction.** As it answers, Sonnet's estimate is no closer than the graph's (1.75×): the typical item cost 0.66 of it. Corrected by the factor learned from the other items, it's off by 1.55×.
- **Averaging hedges.** Over the older half of the items (by when they were made), the factor was 0.71. Applied to the newer half, the average was off by 1.39× there, while the graph's estimate alone was off by 1.22×. Neither estimate is ahead on every slice of so little data. The average doesn't depend on which of them turns out better.
- **Sonnet, not Haiku.** Averaged the same way, Haiku's estimate is off by 1.55× against Sonnet's 1.46×. An estimate is made once per item and kept (below), so the bigger model costs little more.

76 of the 93 items get the graph's estimate from an ancestor and 17 from the whole graph. With 3–4 neighbours, the graph's estimate was off by 1.24× (16 items). With 5–9 it was off by 1.70× (38), with 10 or more by 1.63× (22), and from the whole graph by 2.37× (17).

Why not the others:

- **Text similarity by word overlap mostly finds siblings.** For 36 of the 39 items where TF-IDF found neighbours, they included one under the same parent, and on those 39 items the ancestor did better (1.42× against 1.65×). A model reading the text does what word overlap couldn't: given only anchors for scale, with nothing from the item's part of the graph, corrected Sonnet was off by 1.53×.
- **Description size predicts nothing.** Its rank correlation with cost is 0.15, and its estimate is worse than the global median. How long an item's description is depends on who groomed it, not on how big the work is.
- **Diff size tracks cost** (rank correlation 0.58), but it's known only once the work is done. It can explain an actual cost, not estimate one.
- **Labels:** only 17 of the 93 items link an issue at all, and on those the labels predicted worse than the global median.
- **Tags** ([ADR 31](0031-tags.md)) are on sessions, not items, so an item has none before its first session starts.
- **The model the work runs on:** there's nothing to compare yet, with 206 of 210 sessions on Opus. When an account's sessions run on more than one model, the neighbours and anchors are those on the model in question, once there are enough of them. Until then it isn't a criterion.
- **Unattended, and design against build,** barely move the error. Design items do cost less (median $3.55 against $4.90), but not reliably enough to split on.

### How it's shown, and when it isn't

- **A figure, a range, and where it comes from:** "≈ 5% of a window (3–7%), from 8 items under *Autopilot paces runs well* and a model's reading". The range is the factor that held half of the past items within it around their estimates: ×/÷ 1.46 on the data, where 46 of the 93 fell inside it. It's worked out again as items get their costs. The share of a window uses the account the graph's runs go on, or the owner's first Claude account. Without a fit for that account, it's shown in dollars. Without a model's estimate, the source says so.
- **A done item shows its actual cost** beside the estimate it had when its work started, so the owner can see how good the estimates are.
- **Too little data: no estimate.** Fewer than 10 costed items in the graph means no estimate at all, only "no estimate yet". Below that, the graph's median is a guess in disguise, and the model has too few anchors to go by. A done item whose sessions ran on Codex, or whose sessions aren't all in the store, has no actual cost and shows none. An open or ready item has no actual cost yet, but still shows its estimate when the graph has enough data. An item never shows an actual cost until it's final.
- **For sums, the neighbours' mean.** Cost is skewed, and an estimate made to be close for a single item is low for a sum of items. Across the 93 items, the chosen estimates add up to $540 against an actual $928, and the graph's medians to $572. Sonnet's uncorrected figures add up to $879, and the neighbours' means to $966. So a figure that adds items up uses each item's neighbours' mean: the weekly suggestion's cap on ready items, and what a run's sessions need in the last window. That's the simplest of these, and the closest. A single item's figure is the chosen estimate. Per item, the neighbours' mean is off by 1.72× (53% within a factor of 2); it runs high, and the typical item cost 0.84 of it.

### Where it's used, in order

1. **The work graph.** Done items show their actual cost, and ready and open items their estimate. This comes first because it acts on nothing. It lets the owner judge the estimates before anything depends on them, and the costs it records are what everything after it reads.
2. **Autopilot.** Two parts:
   - The flat figures become per-item ones. In the last window, what a session needs is its item's estimate (neighbours' mean) rather than the mean of the run's finished sessions. The weekly suggestion's ready-items cap sums the estimates of the ready items rather than charging each the flat average. On the data, per item, the flat mean is off by 2.53× (38% within a factor of 2) and the neighbours' mean by 1.72× (53%); over all 93 items, the neighbours' means summed to $966 against an actual $928.
   - In the last window, a run starts the first ready item whose estimate fits what's left, rather than none at all when the next in rank doesn't fit.

   This is second because it acts on the estimates, so it waits until the graph has shown them for a while.
3. **Starting a session for an item.** The new-session page shows the item's estimate. It's the same figure as on the graph, where the decision to spend is made.
4. **Choosing a model: later.** It needs costs on more than one model, which the data doesn't have. It comes once an account has, say, 10 costed items on a second model. Then the estimate for each model shows next to how often its work merged.

### The query, and caching

- **Spend is kept per session, read in pieces.** When a session settles, the runtime reads what it spent since the last read, or since it started, and adds that to the session's row in Postgres, with the time read up to. A session woken and settled again gets another read, from where the last one stopped, so nothing is read twice. Earlier spend doesn't have to be in the store any more. The reader is the one pacing already has (`Query::spent` in `pace.rs`), narrowed to the session and its sub-sessions by a `sloppod.session.id=~"…"` selector. Reusing it means the deltas, the older cumulative series, resets and both spellings of the names are handled in one place.
- **An item's cost is worked out from those rows when it's read.** It's the sum, over the sessions ever linked to it (the relation above), of each session's dollars divided by the number of items that session was ever linked to. Linking a session to another item, or reopening an item, changes the figure the next time it's read, with nothing to invalidate. Unlinking changes nothing: the session's spend stays with the item, and the split stays as it was. While the item is open again, its actual cost isn't shown (above).
- **The graph's estimate is computed from those rows, not from VictoriaMetrics.** Reading the graph, the frontier or the new-session page makes no metrics query. The neighbours' median and mean come from the costed items under each ancestor. That's at most a few hundred rows per graph, cheap enough to work out as the graph is read; it doesn't need a cache of its own.
- **The model's estimate is a judgement of the runtime's** ([ADR 26](0026-runtime-inference.md)): a purpose of the `inference` service, with its reply schema (`{estimate_usd}`), on the owner's account, through the utility session, with Sonnet as the model for this purpose. It's kept on the item with a hash of what it was asked: the item's title and description, and the anchors with their costs. It's asked again only when that hash changes, at most once an hour per item, so an item gets a few estimates over its life, not one per read. On the data, one estimate took about 4,100 input and 460 output tokens; the graph had 97 open items. The estimate an item had when its first session started is kept separately, and is what a done item shows next to its actual cost.
- **The correction factor** is the median ratio of actual cost to the model's estimate over the done items that had a model's estimate before their work started. Until 10 such items exist, the factor comes from estimates the runtime makes for done items when it backfills (below), each with the item left out of its anchors, as in the comparison above.
- **Backfill:** at start, settled sessions since the telemetry began with no row yet are read, a few at a time, so a restart or a new deployment fills in without a burst. Done items get a model's estimate too, until there are enough for the correction factor.
- **What it costs VictoriaMetrics:** little, at this scale. Every session's total over the 12 days touched 2,090 series in 337 ms cold, and 6,255 series (cumulative and delta, every label set) in under 10 ms once VictoriaMetrics' rollup cache was warm. One item's sessions touched 18 series in 1 ms with the cache off. Each session has about 4 series of the counter, so even a fleet of thousands of sessions reads in well under a second, once each time a session settles.
- **Retention:** spend that's been read no longer depends on the metrics store keeping its data. Only a session that settles while the store is down, or after the store has dropped its spend, misses that spend. It's then left uncosted, and so are its items, rather than counted short.

### Consequences

- Good: an item's estimate is off by 1.46× on the data, and 68% of items fall within a factor of two of it. Without a model, the graph's estimate alone is off by 1.69×.
- Good: autopilot plans with a figure per item: its neighbours' mean is off by 1.72× per item where the flat average is off by 2.53×, and adds up to within 4% of the actual total.
- Good: the owner sees what work costs, by item and by part of the graph, without opening a dashboard.
- Good: no new data source, and nothing slow at read time. One small query each time a session settles, from a reader that exists, into one table, and a model's estimate kept until what it was asked changes.
- Bad: the estimate is still rough, and a few items take most of the spend. None of the candidates saw the $248 item coming; Sonnet came closest, at $17. It's for planning, not a quote.
- Bad: estimates spend the owner's quota, about 4,500 tokens of Sonnet each, through the utility session. The model reads items' descriptions, which agents write, so a description can steer its figure. The worst that does is a wrong estimate, which ADR 26 allows for: estimates are advisory.
- Bad: an item's estimate can move when the item's description changes, or when its ancestor gets another costed item.
- Bad: it rests on 3.2 days of data, one owner, one graph and one model. The numbers above should be checked again once there's a month of it. The build item does that before autopilot uses the estimates.
- Bad: reviews, and work done by Codex, aren't in the figure yet.

## More Information

Considered and not chosen:

- **The runtime keeps its own running total per session** as it forwards each export, rather than reading VictoriaMetrics back. The runtime decodes every export already to stamp it, so it could add up the cost counter as it goes, with no dependency on the store or its retention. But it would be a second copy of what VictoriaMetrics holds, written to Postgres every minute per session, with its own delta and cumulative handling. ADR 32 kept usage history out of Postgres for the same reason (its note of 2026-12-05 on the suggestion). A run on a Claude account needs the query API anyway. Reading it once per finished item gets the same figure for a fraction of the writes.
- **A statistical model fitted over several features** (ancestor, size, kind, text). With 93 items, it would fit the noise.
- **The model's estimate alone**, corrected (1.55×), or the graph's alone (1.69×). Averaging them did better than either on all the items, and over the newer half the graph's was ahead. Averaging doesn't depend on which turns out better.
- **A range from the neighbours' quartiles.** It describes the neighbours, not the item, and with few neighbours it's narrow: an item's actual cost fell within its neighbours' quartiles only 33% of the time. A range holding 80% of past items (×/÷ 2.65 on the data) would be honest too, but so wide that it says little.

2026-12-08, how the model's estimates were tried: each of the 93 items was estimated once by each model, leaving it out of its own anchors, with the item's description as it reads now. Some descriptions were added to after work on them had started, which may favour the model. The calls went straight to the Messages API, not through the utility session ADR 26 requires; the runtime makes them through `inference`. The prompt gave the project in one sentence and said what a cost is, then listed the anchors, then the item, and asked for one line of JSON at the end.

2026-12-14, sessions on endpoint models (#924): Claude Code prices every model at Anthropic's rates, so its cost counter is no measure of what a session on an endpoint model spent (a DeepSeek flash sub-session counted $164.68). What a session spent is now Claude Code's cost counter less its series stamped with an endpoint model (`sloppod.model` = `endpoint:…`), plus what the endpoint recorded for the session's own keys (LiteLLM's key info, `endpoint_spend`). A session whose series name more endpoints than it has keys of its own with spend recorded (a shared key, an endpoint that isn't LiteLLM) has no dollar figure, as a Codex session hasn't, and leaves its items uncosted. The runtime keeps what it reads in `session_costs`, a table the release before doesn't write.

2026-12-21, endpoint models priced from their tokens (decided by bo0tzz in session 1f70ff32): the note of 2026-12-14 took what LiteLLM recorded for a session's own keys, which prices nothing on a shared key or an endpoint that isn't LiteLLM, and can't feed the dashboards, which read the metrics store. What a session spent on an endpoint model is now its tokens on the model by type (`claude_code.token.usage`, kept per session, model and type in `session_tokens` as the runtime reads the cost counter) times the model's price per token of that type, as its endpoint publishes it (LiteLLM's model info, which the runtime reads with a session's key every five minutes while a session is on the model and keeps in `endpoint_prices`). A model with no cache prices of its own is charged its input price for cached tokens. A model with no input or output price is unpriced: a session with tokens on it has no dollar figure and leaves its items uncosted, rather than counting them as free or at Opus's rates, until the model has a price. The runtime exports the prices it keeps as `sloppod.endpoint.price`, so the Spend and Work dashboards price endpoint models the same way, and the Spend dashboard shows the tokens with no price. Not chosen: leaving endpoint models out (they'd show as free), and LiteLLM's spend logs (they need an admin key, and requests tagged by session).
