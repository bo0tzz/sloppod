# 30. Work is tracked in sloppod as a graph of items

- Status: Accepted
- Date: 2026-10-29

## Context and Problem Statement

The order of work on sloppod lived in a GitHub issue, "Priorities" ([#255](https://github.com/bo0tzz/sloppod/issues/255)), kept there rather than in a session's context, which compaction erodes. A month of using it showed its limits:

- Every change was a proposal replacing the whole body; an item couldn't be ticked or moved on its own.
- It had no link to what was running: which sub-session was on what lived in the parent's context and in issue text.
- It drifted from reality between rewrites: items finished and pull requests merged, and the list caught up only when someone rewrote it.
- A flat list hides why things wait. "After #345 lands" or "needs a decision first" were prose, so nothing could tell what was ready to start.

The issues themselves drifted too: tracking issues listed work long since done, and nothing tied an issue to the pull request or session working on it.

Agents do most of the planning and bookkeeping, and a parent session's context isn't a place to keep it. Where should the work, its order and its state live, and who may change them?

## Decision Outcome

**Work is a graph of items kept by the runtime.** An item is something to get done; an edge says one item waits on another. What's ready is what nothing unfinished blocks.

- **Items:** a title, a short description, a state (`open`, `active`, `done`, `dropped`), a rank among its siblings, and links. An item can stand for a piece of design, a bug, or a group of other items (a parent).
- **Edges:** `blocks` (B can't start until A is done) and `part of` (A is a child of B). Both are acyclic; adding an edge that would close a cycle is refused. Order among items that are ready at once is their rank, so the graph says what *can* go next and the rank what *should*.
- **Several graphs.** An owner keeps as many graphs as they have separate lines of work, e.g. one per project or effort. Sessions on unrelated projects work in different graphs and don't see each other's items. An item and its edges belong to one graph, and a `work` grant names the graph it covers.
- **A layer over issues, not a replacement.** An item should usually link a GitHub issue, which stays the record of what's wanted: its body, its discussion, outside contributors. The item holds what the issue can't: where it sits in the graph, its state, and what's working on it. An item needn't have an issue (a design step, a check), and an issue needn't have an item (the long tail).
- **Not tied to a session.** Graphs belong to their owner ([ADR 23](0023-users-and-ownership.md)), and later to a project ([ADR 1](0001-sessions-decoupled-from-directories.md)); sessions come and go while an item stays. A session that works on an item is linked to it, as are the pull requests and proposals that carry it out.
- **State follows what happens.** The runtime already watches pull requests ([ADR 4](0004-asynchronous-interaction.md), #107), sub-sessions' reports ([ADR 27](0027-sub-sessions.md)) and proposals ([ADR 3](0003-proposals-and-trusted-executor.md)), so items move with what's linked to them, and nobody has to rewrite a list for it to be true. A link either *completes* the item (the pull request or issue that finishes it) or is only *related* (earlier attempts, background, a session that looked into it). Then:
  - An item is `active` while a linked session works on it or a completing pull request is open.
  - An item is `done` once every completing link is finished (a pull request merged, an issue closed as completed) and every child is `done` or `dropped`. A completing pull request closed without merging stops counting as one, rather than finishing the item. A parent with no links of its own is done when its children are.
  - An item with no completing links is only done when someone says so, and saying so is refused while a child is unfinished.
  - Only `done` and `dropped` release what an item blocks, so a dependant never starts while part of the work it waits on is still open.
- **Agents do most of the operating, under a grant.** Reading and changing the work graph is a capability ([ADR 2](0002-capabilities.md)), `work`, for one graph, with a level:
  - `read`: see the graph.
  - `track`: also add items and edges, link sessions, pull requests and issues, and move items between `open`, `active` and `done` (within the rules above). Enough for a session doing its share and filing what it finds.
  - `plan`: also rank, reparent and drop items (any move into `dropped`, by whichever tool), and reopen dropped ones. That's setting priorities, so an agent's `plan` changes are proposals ([ADR 3](0003-proposals-and-trusted-executor.md)): the owner approves them, shown as a change to the graph, unless a standing approval for that session approves them automatically.

  The owner always has `plan`. A sub-session gets at most its parent's level (attenuation), by default `track`. Like any grant, the owner sets and changes it per session.
- **Every change is recorded and can be undone.** Changes are events (who, which session, what, when), shown in the item's history, and a change can be reverted from there. `track` changes apply at once: they're bookkeeping, and the owner sees and corrects them after the fact rather than approving each one. `plan` changes wait for approval as above, and one approved automatically is still shown to the owner as a notice, so a reprioritisation doesn't go unseen.
- **Agents read it where they need it.** Tools on sloppod's MCP server (`list_work`, `update_work`, ...) at the session's level. A session linked to items is told them in its prompt, and the frontier (what's ready, by rank) is one call away, so a parent re-reads the plan after compaction instead of relying on memory.
- **People see it in the UI** as the graph and as the ready list, next to the sessions and proposals working on each item; the home dashboard ([#137](https://github.com/bo0tzz/sloppod/issues/137)) shows the frontier. The new-session page offers the first few ready items of each graph, and clicking one starts its session straight away; every open item in the graph's view starts one too, through the new-session page with it picked (`/new?item=<id>`), where the user can add to the draft before sending: a session started for one is linked to it from the start, which claims it, and holds a grant of its graph.

### Consequences

- Good: the plan is current without anyone rewriting it, says why things wait, and links to the sessions and changes carrying it out.
- Good: agents keep the plan in the runtime rather than in their context, so compaction and new parent sessions lose nothing.
- Good: issues go back to being records of what's wanted; tracking issues that list other issues aren't needed.
- Bad: two places to look, the issue for discussion and the item for state; the UI has to make the link obvious both ways.
- Bad: reprioritising by an agent waits for the owner unless they turn on auto-approval for the session, and with it on, a bad reprioritisation can stand until the owner looks (the notices and undo bound that).
- Bad: one more model to build, store and show, with its own API, tools and UI.

## More Information

Considered and not chosen:

- **GitHub issues only,** with labels and a tracking issue: what #255 was. No dependencies, whole-body edits, no link to sessions.
- **GitHub Projects:** fields, iterations and a board, but no dependencies between items, nothing sloppod can tie to its sessions and proposals, and every change a GitHub write, which sessions make only through proposals.
- **A flat ranked list:** simpler, but it loses why an item waits, which is the part that kept going stale in prose.
- **Every agent change as a proposal** (as #255 was): safe, but most changes are bookkeeping, and approving each one is the friction this replaces. Only `plan` changes are proposals; `track` changes rely on undo instead.

Open questions:

- Whether `blocks` should also be inferred, e.g. from stacked pull requests or a migration depending on another.
- Whether an item that links an issue mirrors its title and closes it when done, or only reads from it.
- Whether a sub-session's items are visible to its siblings. (Projects became tags, [ADR 31](0031-tags.md); whether a tag offers a graph is left open there.)
- Whether an item can block one in another graph, e.g. a shared dependency of two projects, or whether that's a sign they're one graph.

2026-10-29: stage 1 is built ([#384](https://github.com/bo0tzz/sloppod/issues/384)): graphs, items, edges, links and events in the database, the rules in one module, and the owner's REST API (`docs/api.md`, "Work"). Choices this ADR left open:

- **`part of` is a parent column.** An item is part of at most one other, so the parts form a tree. A part waits on what blocks the items it's part of, and an item waits on its parts. No edge may leave an item waiting on itself that way, so neither a parent nor a part can block the other.
- **Ranks are numbers.** A placed item gets a rank between its neighbours'. When there's no room left, the siblings are spread out again. Across the graph, the frontier orders items by their ancestors' ranks first.
- **Links carry a status:** `open`, `finished` or `abandoned`. Later stages set it by watching what the link points at; for now the owner sets it. A session link that's open makes its item active, as does an open completing pull request or proposal. Items remember whether the rules or a person set their state: what the rules made done or active goes back to open once nothing makes it so, while an item done by hand with nothing linked stays done. A state the rules would set anyway counts as theirs, so one an undo restores still follows its links.
- **Undo is an inverse event.** Undoing a change makes the inverse change and records it as an event that names the one it undoes. Undoing that event redoes the change.
  - A change can be undone only while its effect is still there.
  - Items are never deleted. Undoing an item's creation drops it.
  - State changes the rules make are recorded as automatic and can't be undone: they follow links and parts.
- **What's ready** is the open items with no unfinished parts that nothing unfinished blocks, directly or through an item they're part of, and that aren't inside a done or dropped item. Active items are under way, so they aren't in it.

2026-10-29: stage 2 is built ([#385](https://github.com/bo0tzz/sloppod/issues/385)): the `work` grant, sloppod's MCP tools, `plan` changes as a proposal kind, and linked items in the prompt. Choices:

- **A grant per graph.** `work` grants carry `{graph, name, level}`. The owner grants them from the session's grants list, `track` by default. A session can hold one per graph.
- **Tools by level.** `list_work` from `read`, and `update_work` from `track`. `propose_work_plan` is shown only at `plan`, and refused below it. A session without a grant sees none of them. Every call is checked against the graph its grant names, so an item in another graph can't be reached.
- **What `track` covers.** It adds and edits items (placed last among their siblings, since ranking is `plan`), moves them between `open`, `active` and `done`, adds and removes blocks, and links work. The rules of stage 1 still decide what a move may do. Moves into `dropped` and out of it are refused there, at any level, and point to the proposal. That is checked under the graph's lock, so a drop that lands between the agent's read and its change is never undone.
- **The plan proposal** (`sloppod.work.plan`) targets the graph's id, so a standing approval for the session and graph approves it. It's carried out change by change as the session's changes, so each is in the item's history and can be undone there. It's carried out only if the session still holds a `plan` grant of the graph then: one revoked or narrowed while it waited changes nothing.
  - An automatically approved one shows up for the owner as any proposal does: listed with `decided_by: standing-approval:<id>`, and broadcast. A separate notice for it waits for the UI work.
- **Attenuation.** A sub-session's grant of its parent's graph is at most `track`, and never more than the parent's.
- **The prompt** names the graphs a session is granted, with their levels, and the items it's linked to by a session link. It also says to read the frontier after a compaction. It's built when the agent starts, so a link made later is in the tool's answer, and in the prompt from the next start.

2026-10-29: stage 3 is built ([#386](https://github.com/bo0tzz/sloppod/issues/386)): items move with what's linked to them. The runtime sets a link's status as what it points at moves, through stage 1's rules, and records each change with `sloppod` as its author.

- **Pull requests.** The PR watcher (`pulls.rs`) moves links to the pull requests it watches on every poll: open, merged (`finished`), or closed unmerged (`abandoned`).
- **Issues, and pull requests no watcher covers.** These are polled every minute until webhooks ([#204](https://github.com/bo0tzz/sloppod/issues/204)), as the owner's GitHub App, while their link is `open`.
  - An issue closed as completed is `finished`; one closed as not planned or a duplicate is `abandoned`.
  - Links that are no longer open aren't polled, so an issue reopened later isn't seen, and neither is a repository the App isn't installed on.
- **Proposals.** A pull request or stack that a proposal opens is linked to the items its session is linked to, with the same role as the session's link. So the pull request of a session that completes an item completes it too. A proposal is marked once that's done (`work_followed_proposals`). One carried out without the mark, however long ago, is linked by the next minute's pass, so a failure or a restart in between loses nothing; those carried out before following existed were marked when it arrived. After that it's left alone, even once someone unlinks what it linked.
- **Sessions.** Links to sessions and proposals store the id in canonical form, however it was written, and older ones were rewritten to it. A session link is `open` while the session acts, and `finished` once it has an executed report (a sub-session's `report_done`), or while it's parked as settled, its pull requests merged or closed (ADR 25's note of 2026-12-04, #509). It's `abandoned` once the session is parked, stopped or deleted otherwise. This is checked every minute, and at once when a report is carried out. A sub-session that's given more work after reporting stays `finished`.


2026-10-29: stage 4 is built ([#387](https://github.com/bo0tzz/sloppod/issues/387)): the work graph in the UI.
- **Pages:** `/work` lists the owner's graphs and makes new ones. `/work/<id>` shows a graph: its ready list (the frontier, by rank) first, then the rest grouped by state with what blocks each, and a structure view. The structure view is the graph's edges as a list, not a diagram: parts are indented under what they're part of, by rank, and each item says what blocks it.
- **An item's detail:**
  - description and state;
  - links, each opening where it lives (GitHub for issues and pull requests, a session's page);
  - blockers and parts;
  - its history, with undo for each change except the rules' own.
- **Editing as the owner:** add items and blockers, link, change state (dropping included), reparent, and rank. Ranking is by dragging an item onto a sibling, or with the item's move up and down buttons, which also work on a phone.
- **Home page:** shows the first five ready items of each graph, as the dashboard ([#137](https://github.com/bo0tzz/sloppod/issues/137)) begins. The sidebar links to `/work`.

2026-12-04: several sessions can work from one graph ([#510](https://github.com/bo0tzz/sloppod/issues/510)), so from `track` the prompt also says to link the session to an item it works on before starting. The link is the claim: it makes the item active, and the frontier leaves active items out, so other sessions skip it. Which item a session works on stays with the user and the session's task; the prompt doesn't tell it to take the frontier's first. A session that stops without finishing removes its link: a session link's status follows its session's phase, so one set `abandoned` by hand would be open again at the next poll while the session runs. Two sessions linking the same item at the same moment aren't refused yet; the claim is a convention the prompt teaches, not a lock.

2026-12-04: a new session can start with a `work` grant ([#510](https://github.com/bo0tzz/sloppod/issues/510)), so a fresh session picks up from the graph without a grant added after it starts. The new-session card lists the owner's graphs beside the other capabilities, and a starting set takes `{capability: "work", params: {graph, level}}`, checked against the owner's graphs like a grant made mid-session (`track` when no level is given). The card asks for `plan`, since a session the user starts coordinates, and every plan change it makes is still a proposal the user approves. With only one graph it's chosen unless the user leaves it out. Graphs aren't tied to repositories, so nothing picks one from the session's repository; projects ([ADR 1](0001-sessions-decoupled-from-directories.md)) may carry one once they're built.

2026-12-04: a proposal link follows its proposal ([#533](https://github.com/bo0tzz/sloppod/issues/533)). Until then it stayed `open` after its proposal was decided, so an item it completes stayed active, and its dependants off the frontier, until someone set the link by hand. Now it's `finished` once the proposal is executed, and `abandoned` once it's rejected, withdrawn or failed; while the proposal waits, is reviewed or is carried out it stays `open`. This is checked in the same minute's pass that follows sessions, which brought the links left open before up to date on its first run, and at once when a proposal is rejected, withdrawn or carried out.

2026-12-04: an item can be marked ready to run unattended ([#542](https://github.com/bo0tzz/sloppod/issues/542)). A session working from an item with the owner at hand asks about a gap in it; with nobody there (graph autopilot, [#543](https://github.com/bo0tzz/sloppod/issues/543), or overnight), the question waits until morning. A session finds the ADRs, the code and how to test on its own; what it can't produce is the owner's decisions. So the mark says only that: the description says what done looks like, and nothing in it still waits on the owner. It adds no fields.

- **Only the owner sets it.** For an agent, marking is a `plan` change (`mark_unattended` in `propose_work_plan`), and no standing approval approves a proposal that includes one, since approving it approves running the item while the owner is away. A proposed mark carries the description as it was then, which the owner reads in the proposal, and is refused if the description has changed by the time it's carried out: the owner approved that text, not whatever replaced it. Proposal kinds can now say per proposal whether a standing approval may approve it (`ProposalKind::standing_approves`).
- **Changing the description clears it,** whoever changes it and however (an undo too), unless the owner's same edit marks it again. Marking and clearing are changes in the item's history like any other, and can be undone.
- **Handing it back.** A session that hits a decision only the owner can make on a marked item writes the question into the description, which clears the mark, and unlinks itself. It doesn't guess, and it doesn't hold the item waiting. The prompt teaches this from `track`, and items say whether they're marked in `list_work` and in the prompt's linked items.
- **The frontier shows it.** In the UI's ready list, a marked item says `unattended`, and the others `to look at`: what the owner settles before they can run alone. Autopilot will start only marked items.

2026-12-04: a session started for an item that links no issue or pull request got no repository: clicking a ready item matches its starting set from the item rather than judging it, and nothing in such an item names one. What's suggested for an item now takes the repositories of the issues and pull requests its nearest ancestor links when it links none itself, and failing that the graph's, if all its items link the one repository. Graphs still aren't tied to a repository; this reads one off what they link.

2026-12-04: graph autopilot is designed ([#543](https://github.com/bo0tzz/sloppod/issues/543)); none of it is built yet. With short sessions ([#510](https://github.com/bo0tzz/sloppod/issues/510)) the owner starts a session for every piece of work, so nothing moves while they're away. Picking the top ready item takes no judgement, so the runtime can do it without spending tokens. The owner runs autopilot when they won't use an account for a while, above all the night before its weekly quota resets: it fills the account's five-hour windows with work from the graph and hands the account back by a time the owner picks.

- **Settings, per graph:** the account, the most sessions it runs at once (its slots), the model, and what each session starts with beyond what its item gives it (the repository, as clicking a ready item matches it, and `track` on the graph). They also hold the paths a pull request may not touch and still be approved without the owner (`docs/adr/` by default; [ADR 3](0003-proposals-and-trusted-executor.md)'s note of this date). Only the owner sets them and starts a run, as only they mark an item unattended: both decide what runs while they're away. No agent tool starts one.
- **A run** is the owner's start, with the time they want the account back. It starts right away; there's no scheduled start yet. A graph has at most one run going, and so does an account, since the run paces the account. A run is a row the runtime keeps (graph, account, start, end, when and why it stopped), so a restart picks it up, and every session it starts records the run.
- **What it starts:** while a slot is free and the window has room (below), the runtime starts a session for the first ready item marked unattended, wrapped-up items first (below), each by frontier rank. It's started the way clicking a ready item starts one, so it's linked to the item, which claims it, before the agent is up. It also gets:
  - the settings' model;
  - review `required` ([ADR 24](0024-automated-review-before-human-review.md)), whatever the owner's default;
  - a standing approval of its pull requests and stacks, with auto-merge ([ADR 3](0003-proposals-and-trusted-executor.md)), so a reviewed pull request merges once CI passes, its item is done, and what that item blocked comes onto the frontier for the next slot. That's how a chain of dependent items moves overnight, rather than by stacking on open pull requests;
  - a model grant naming only the run's account ([ADR 20](0020-switchable-inference-accounts.md)'s note of this date);
  - a first message from the item: its title, description and links, and that nobody is there to answer, so a decision only the owner can make is handed back (the mark's rule above) rather than asked about.

  With no ready item marked unattended, it starts nothing, and looks again as the graph changes.
- **Slots.** A session holds one while it isn't parked. An autopilot session that has been idle for 5 minutes, with no turn, nothing queued and none of its commands running, is parked, whatever it waits for: a review, a merge, the owner's answer. News it has to act on wakes it ([ADR 25](0025-session-lifecycle.md)'s note on [#539](https://github.com/bo0tzz/sloppod/issues/539)) and it holds a slot again; one woken over the target isn't parked for it, it only delays the next start. So a question waiting overnight doesn't hold a slot.
- **The budget is the account's windows.** The five-hour window caps how fast quota is spent, so a night is a couple of windows however many sessions run. A window starts with the first message after the last one reset and lasts five hours, so with autopilot starting right away and each next window starting as the last resets, the boundaries are the current window's `resets_at` + 5 h·k (now + 5 h·k when none is running). The owner picks from them ("back by 02:40, one more window, or 07:40, two"); a time between two stops at the one before it. When one comes after the account's weekly reset, the picker says the windows past it spend the new week.
- **Filling a window, measured as it goes.** How fast a session spends isn't known ahead, so the runtime measures it from the quota gauges it exports ([#487](https://github.com/bo0tzz/sloppod/issues/487), `docs/deploy.md`), read back through `telemetry.metricsQuery`. They're in VictoriaMetrics rather than the runtime's memory because the runtime restarts during a night. Every minute it reads the five-hour window's utilization over the last 20 minutes and the sessions in a turn on the account over the same time: the rise over the average number in a turn is the rate per session. The target is what's left of the window over the time left in it, over that rate, capped by the slots. A run starts one session, and adds one at most every 10 minutes while under the target. Without a rate yet (a new window, nothing in a turn), it doesn't add past two. Without the query API, or when it fails, a run on a Claude or ChatGPT account starts nothing new; starting a run without one configured is refused.
- **Hitting the limit within the night costs nothing.** A window that runs out has its sessions wait for the reset ([#251](https://github.com/bo0tzz/sloppod/issues/251)), and the next window carries on with them.
- **The last window** is where unfinished work would carry on into the owner's own. In it, the run stops starting sessions once what's left of the window is less than its running sessions are expected to need: the rate per session, times how long the run's finished sessions took on average (earlier runs' when this one has none yet). Twenty minutes before the end, each of its sessions is told to wrap up. At the end, those still going have their turn stopped and are parked ([ADR 25](0025-session-lifecycle.md)'s note of this date). A run ends at its time, or once its last window has nothing to start and none of its sessions holds a slot.
- **Wrapping up** keeps the unattended mark. A session that's told to wrap up pushes its branch and calls `update_work` with `wrap_up` and a note of what's done and what's left. That records, on the item, the note, the session and its branch, and removes the session's link. The note isn't written into the description, which would clear the mark. A session that ends without it, or is parked at the end still linked, is wrapped up by the runtime, with its branch and no note. The item is back on the frontier, shown as wrapped up with its branch. The next run starts wrapped-up items first, and that session is told the branch, the note and the earlier session, whose history it can read (`sessions_read`); it works on its own branch, starting from the earlier one. The mark is cleared when a session links the item again or it's done.
- **Endpoint models** ([#461](https://github.com/bo0tzz/sloppod/issues/461), ADR 20) have no windows: their budget is the virtual key's `maxBudget`, which LiteLLM enforces. A run on one fills its slots until the time picked, with the same wrap-up at the end, and needs no metrics.
- **A way out, and a way to see it.** The owner can stop a run at any time: it starts nothing more, and they choose to let its sessions finish or wrap them up now (the notice, then parking 20 minutes later). The graph's page shows the run going, with its sessions and their items, and past runs with what each started, how each ended, and the items it wrapped up. The dashboard's digest of a run is [#137](https://github.com/bo0tzz/sloppod/issues/137)'s.
- **Suggesting a run.** When an account's weekly reset is near and a good part of its quota is left, the runtime suggests a run by the quota meter, with a one-click start: "`seven_day` resets tomorrow 09:00 with 45% left, and the windows before then could use about that much. Run autopilot tonight until 07:40?". The estimate comes from the rates measured in earlier runs; how near and how much are settings.

It's built in steps: settings, runs, slots and the standing approval first, with a fixed number of sessions and a hard end; then wrapping up; then pacing from the gauges; then the suggestion.
