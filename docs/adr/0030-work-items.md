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
- **A layer over issues, not a replacement.** An item should usually link a GitHub issue, which stays the record of what's wanted: its body, its discussion, outside contributors. The item holds what the issue can't: where it sits in the graph, its state, and what's working on it. An item needn't have an issue (a design step, a check), but every open issue has an item, so none is forgotten (2026-12-10 below).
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
- **Sessions.** Links to sessions and proposals store the id in canonical form, however it was written, and older ones were rewritten to it. A session link is `open` while the session acts, and `finished` once it has an executed report (a sub-session's `report_done`), or while it's parked as settled, its pull requests merged or closed (ADR 25's note of 2026-12-04, #509) or having declared itself done (`finish_session`, ADR 25's note of 2026-12-05). It's `abandoned` once the session is parked, stopped or deleted otherwise. This is checked every minute, and at once when a report is carried out. A sub-session that's given more work after reporting stays `finished`.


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

2026-12-04: graph autopilot ([ADR 32](0032-graph-autopilot.md), [#543](https://github.com/bo0tzz/sloppod/issues/543)) changes two things here; designed, not built. A session autopilot parks keeps its item: its link stays `open` while it's parked, for being idle during the run or held after it, rather than `abandoned` as stage 3 has it, and is released by its session handing the item back, wrapping up, settling, or being stopped, deleted or archived. So an item whose work may be only on a parked session's volume isn't started afresh by someone else. And an item can be wrapped up: `update_work` gets a `wrap_up` action (from `track`) that records on the item a note of what's done and what's left, the session and its branch, and removes the session's link, without touching the description, so the unattended mark stays. A wrapped-up item is shown as such, with its branch, in the frontier and `list_work`; the mark is cleared when a session links the item again or it's done.

2026-12-05: the first of those is built, with autopilot's first step ([#543](https://github.com/bo0tzz/sloppod/issues/543)): a session parked while it's held to a run, idle during it or held after it, keeps its link `open`. A run doesn't start an item again that it started once, so an item whose session was stopped or deleted waits for the next run (or the owner). Wrapping up comes with the second step.

2026-12-05: who closes an issue whose item was split into parts. The parts' pull requests each do a step of the issue, so rightly none closes it, and once the last part was done the item waited only on its issue: it showed on the frontier as ready, and a session was started on it whose only work was proposing to close the issue (#487). The open question above stays open for items in general; for these, when a merge leaves an item with every part done or dropped, nothing working on it, and only issues among its unfinished completing links, the runtime tells the session whose pull request merged, in the merge notice, to close them or add what's left as a part. It stays on the frontier meanwhile, so one the session doesn't deal with is still picked up.

2026-12-05: wrapping up is built, with autopilot's second step ([#543](https://github.com/bo0tzz/sloppod/issues/543)): `update_work`'s `wrap_up` records `wrapped_up` on the item (the note, the session, its repository and branch, and its autopilot run) and removes the session's link, in one change that can be undone. Only the session linked to the item can wrap it up. The rules clear the wrap-up, as an automatic change, when the item is done or a session links it again.

2026-12-05: the graph's page is reworked. As stage 4 built it, it was hard to read once a graph had grown: every item showed twice (by state, then in the structure view), done items filled most of it, and autopilot's form sat between the lists. Now `/work/<id>` has two views, items and autopilot (`?view=autopilot`, ADR 32). The items view is the frontier first as "Up next" (the first eight, the rest a click away), each with what it's part of, then the graph as one tree: done and dropped items are left out until asked for, an item with parts shows how many of them are finished and folds them away (kept in the browser per graph), and a filter finds items by title along with what they're part of. A run going shows as a line linking to the autopilot view. An item's detail renders its description as Markdown, opens the items it names (what it's part of, its parts, blockers and what it blocks), keeps its forms for links and blockers closed until asked for, and folds its history.

2026-12-06: items can be referred to in messages. Pasting an item's title or id into the chat was ambiguous for the agent and nothing the user could click. Now a message refers to an item by a Markdown link to `/work/<id>` with its title, which gives the agent the id and the user a link. The composer turns a pasted link to an item of this site's (or its bare id) into one once it has the title, and the prompt of a session with a `work` grant tells it to write them. The web UI renders such links, a bare id of one of the owner's items, and an id alone in a code span as a link showing the item's title, looked up with `GET /work/items/{id}`; an id that isn't one of the owner's items stays text. A link to an item opens in the app, not a new tab: `/work/<id>` with an item's id opens the item in its graph's page. The cards of `list_work` and `update_work` calls link the items they name, and for `update_work` the item its answer starts with (the new one, for `add_item`). Sessions could get the same treatment later (session ids, `session:seq` pointers).

2026-12-06: the merge notice of the last part reaches its session ([#610](https://github.com/bo0tzz/sloppod/issues/610)). As first built, it never fired: at the merge, the session that opened the pull request still held its part open by its own link, which finishes only once the session settles, so the item didn't yet wait only on its issues and the check stopped at the part. Now it's checked as if that session had settled: its links counted finished and the items they're on settled again, in memory only. That session is told while it's still at hand, and a proposal to close the issue keeps it from settling until it's decided, so under an autopilot run, which keeps a parked session's link open, the item isn't on the frontier meanwhile. A session started on an item left to its issues (one the told session didn't deal with) can now declare itself done with `finish_session`, so its link finishes even though it opened no pull request.

2026-12-06: a session's first part for an item says it's a split. A session filed a follow-up it found as the first part of an item with work of its own that nobody had started ("Map the second tier", under the crate split). Since a parent with no links of its own is done when its parts are, the item finished by itself when that part merged, with none of its own work done, and nobody noticed until the user asked where its items were. Now `update_work`'s `add_item` refuses a part for an item that has none unless it passes `split: true`, saying that a split moves all of the item's remaining work into parts and that an item that only feeds into another goes beside it and blocks it. Items with parts already take more without it, and the owner's own edits and approved plan moves aren't affected. Autopilot's grooming prompt says to pass it when splitting.

2026-12-07: time blockers. Some items can't usefully start the moment their blockers finish: they need time to pass first, usually for data to build up after a deploy. Prose in a description didn't stop the frontier or autopilot taking them, so a session was spent finding out it was too early (discussed in session 5181aeac). A time blocker is a kind of blocker, not a separate field, so "not ready yet" stays one concept:

- **A date.** An item can be blocked until a time (`blocked_until`), set with the owner's API, the UI, or `update_work`'s `block` with `until` (a date is midnight UTC). At most a year off.
- **A delay on an edge.** A `blocks` edge can carry a delay: the blocked item also waits that long after its blocker is done. That's the common case, since a deploy's date isn't known when planning. The delay counts from when the blocker was done, which items now keep (`settled_at`, filled in for items settled before from their last state change). Before the blocker is done the delay is no wait of its own, since the blocker is work. A dropped blocker releases at once: nothing landed to wait after.
- **No new rule for what's ready.** A time blocker counts as unresolved until its time, on an item or on one it's part of, like any blocker, so the frontier and autopilot skip the item. What's ready is worked out against the clock each time it's read, so nothing has to fire for an item to join the frontier on time, and autopilot's next pass (every minute) sees it. The design expected a runtime timer here, shared with `wait_for`; none turned out to be needed, so there's none to share.
- **A leaf nothing can start.** A time blocker isn't an item, so what an aimed run needs is unchanged by it; a needed item only time holds is reported as waiting on `time`, with when it lets go, and an aimed run waiting on one that lets go before its end isn't stuck.
- **Shown** in `list_work` (`blocked by: <id> (+7d)`, then once the blocker is done until when it holds the item, or the date), the item view, and the UI's rows and item detail, which also set them. Changes are `block` events (one changing a delay has a `before`) and `until` events, undone like any other. Setting a delay is `track`, as blocks are; `propose_work_plan` covers none of it.

2026-12-08: links follow events, not the minute's pass. A session link moved only on stage 3's minute pass, so a settled session's item stayed active for up to a minute after the session parked, and its dependants off the frontier (seen 2026-12-06: #647 merged, its session settled at 12:21:52, its item done a minute later). Now:

- **Sessions.** A trigger on `sessions` notifies the runtime (`work_session_moved`, with the session's id) whenever its phase, settling, deletion or the autopilot run holding it changes, and the runtime follows that session's links at once. Being in the database, it catches every path that moves a session (parking, settling, stopping, waking, deleting, autopilot letting one go) without each having to remember to. When the listening connection is lost, the notices meanwhile are, so it follows every session's links once it's back. A carried-out report still finishes its session's links at once.
- **Proposals** follow on each change of status, as before.
- **Issues and pull requests no watcher covers** are looked at when GitHub's webhook ([#204](https://github.com/bo0tzz/sloppod/issues/204)) tells of them (an `issues` delivery, a pull request's, or one about the whole repository), and otherwise polled as the PR watches are: every minute for a repository that sends no deliveries, every five minutes as a backstop once it does.
- **A reconcile pass** at start and every 15 minutes follows every link to a session or a proposal and links what executed pull request and stack proposals opened where that was missed. It's what keeps stage 3's guarantee that a failure or a restart in between loses nothing, now that nothing else goes over them all.

2026-12-10: a session can add an item marked unattended in one step.
Until now that took `add_item` and then `propose_work_plan` with `mark_unattended`, and the second is there only at `plan`, so a session at `track` filing a follow-up for autopilot couldn't ask for the mark at all.
Now `update_work`'s `add_item` takes `unattended: true`: it adds the item unmarked as before and, in the same call, files a `sloppod.work.plan` proposal marking it, carrying the description as written; the answer gives the item's id and the proposal's.
Who decides doesn't change: no standing approval approves the mark, and it's refused if the description has changed by the time it's carried out.
Since only the owner decides the mark, asking for it widens nothing, so this works from `track` as well as `plan`, and the proposal is carried out with a `track` grant still held.
Only the mark on the item just added is proposed this way (the runtime sets `added_unattended` on its payload, which `propose_work_plan` never does); marking an item that already exists stays a `plan` change through `propose_work_plan`.

2026-12-10: every open issue has an item ([#611](https://github.com/bo0tzz/sloppod/issues/611)).
"An issue needn't have an item" let issues be forgotten: nothing in the graph linked them, so nobody came back to them (on 2026-12-05 #343, #585 and #610 had none; on 2026-12-08 #47 and #633).
Now every open issue of a repository a graph covers is linked from some item, though not one item per issue: an item can link several.

- **Filing places it.** `propose_issues` takes a `work` per issue: an item to link it from (`item`, completing it unless `role` says related), or the parent of a new item for it (`parent_id`), titled as the issue and completing with it.
  It's checked when proposed and again as the issue is filed (a named parent must still have parts), and the item is linked or added in the same step.
  The prompt of a session holding a graph at `track` tells it to set it.
- **A sweep catches the rest.** As often as linked issues are polled (every minute for a repository that sends no deliveries, every five minutes once it does), and at once when GitHub's webhook tells of an issue opened, reopened, transferred or unlabelled, the runtime looks at the open issues of each graph's repositories (those its items link issues or pull requests of), as the owner's GitHub App.
  Its listing of a repository's open issues stands in for reading each linked issue it lists, so a repository with many linked issues costs a listing per poll rather than a read of each; only a linked issue it no longer lists open is read on its own.
  An open issue no item of the owner's links gets an item of its own, completing with it, under the graph's Inbox: a top-level item the sweep makes when it first needs one, and makes again if it's dropped.
  Triage is moving each where it belongs, or dropping it.
  The Inbox shows on the graph like any item, and the home page shows how many issues wait in each graph's.
- **What counts as placed.** An issue linked from any item, in any state, done and dropped included, is left alone: closing an issue whose item is settled is a different job ([#610](https://github.com/bo0tzz/sloppod/issues/610)).
  An issue linked in another of the owner's graphs counts too, so a repository two graphs cover files its issues once.
  An issue an approved `propose_issues` has filed and is still placing (by the mark it leaves in the body) is left to that proposal: it files the rest of its batch first; once the proposal is carried out or failed, the sweep takes the issue if it's still unplaced.
- **What's never swept.** Pull requests, and issues with a label the deployment lists (`work.skipLabels`, empty by default), such as `wontfix` or Renovate's Dependency Dashboard label.
