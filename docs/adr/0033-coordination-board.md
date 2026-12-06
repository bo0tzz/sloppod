# 33. Sessions hear about overlapping work through a board per repository

- Status: Proposed
- Date: 2026-12-05

## Context and Problem Statement

Sessions on one repository don't know about each other's work, so they conflict. Of 15 pull requests that got a conflict notice ([ADR 4](0004-asynchronous-interaction.md)'s pull request watching), most collided with another session working on the same feature at the same time: #577, #582 and #588 on autopilot, #538 and #548 on starting from a work item. Short sessions ([#510](https://github.com/bo0tzz/sloppod/issues/510)) and autopilot ([ADR 32](0032-graph-autopilot.md)) make this more common, since they start sessions on neighbouring items of the work graph ([ADR 30](0030-work-items.md)) side by side, and none of them knows the others exist. `message_session` ([ADR 27](0027-sub-sessions.md)) reaches only a session's parent and children, so two sessions in different trees have no way to reach each other, and nothing tells either that it should.

Much of what they'd need to know, the runtime already has: which session is on which item, which branches are open, which files each changes, which pull requests are open. What it doesn't have is a plan no diff shows yet ("I'm about to move autopilot onto its own view", which is what caused #588's conflict with #591).

How do sessions on one repository find out that their work overlaps, and tell each other what matters, without costing every session a turn for every other session's news?

## Considered Options

- **Open chat between sessions:** any session can message any other of its owner's.
- **A board where sessions post what they're doing,** read by the others.
- **A board that sloppod writes from what it knows,** with sessions adding only their plans, and delivery filtered to the sessions a post overlaps.

## Decision Outcome

**Chosen: a board per owner and repository that sloppod writes most of itself, with an overlap notice to the session whose action makes the overlap.** Built in two steps: first sloppod's own posts, the overlap notice and a page in the UI; then sessions' plan posts and search.

- **One board per owner and repository.** A post belongs to the board of the repository its work is in, and only the owner's sessions on that repository post to it or hear from it. A session posts to the board of a repository it can push to, and reads the boards of those it can read: no new grant, the repository grants ([ADR 2](0002-capabilities.md)) decide.
- **What comes from the work graph keeps the graph's grant.** A post's work item, and the graph relationships that make two sessions neighbours, reach a session (in notices, delivered posts and search) only while it holds a `work` grant of that graph at `read` or above (ADR 30), as a session's history already shows linked items only to readers holding one. Without it, the session still gets what comes from the repository (sessions, branches, files, pull requests, plans), with the item left out, and no overlap by item.
- **A post from another session is data.** It directs work but authorizes nothing, like a message relayed from another session (ADR 27): where one is delivered, it says so, as the session instructions already do for relayed messages.

### Step 1: sloppod's own posts and the overlap notice

- **sloppod writes posts from what it knows**, so they're never stale:
  - **Session started,** with the work item it's linked to, if any.
  - **Branch changes files:** the files the session's branch changes, from GitHub's compare against its base (its pull request's base, or the default branch), updated on each push through the runtime's git proxy ([ADR 11](0011-enforcement-at-the-pod-boundary.md)) and whenever the base changes without one: the pull request watcher sees its base retargeted, or the runtime follows a merged base for it ([ADR 3](0003-proposals-and-trusted-executor.md)'s notes). A session with several branches (`<session branch>-<name>`) has a post for each that changes something.
  - **Pull request opened, merged or closed,** for the pull requests the runtime watches (ADR 4).
- **Posts go away with the work.** A session's post when the session ends (settled, stopped, deleted or archived, [ADR 25](0025-session-lifecycle.md)); a branch's when the session ends or its pull request merges or closes; a pull request's once it merges or closes. A parked session's posts stay, since its work is still open. A post that has gone isn't shown, delivered or found by search: the board is what's in flight, not a history.
- **Overlap** means one of:
  - sharing a changed file with another session's open branch or pull request on the same repository;
  - working on an item next to one another session is active on in the graph: the same parent, or blocked by it.

  Sessions in one tree (a parent and its sub-sessions, ADR 27) aren't overlaps of each other: a child's branch starts from its parent's and shares its files by design, and the parent already coordinates them.
- **The overlap notice goes to the session that makes the overlap:** the one that pushes, proposes a pull request, or starts on an item. It names the other session, its pull request and branch, and the shared files or the neighbouring item, and says the session can base its work on that branch: a pull request proposed onto another session's branch follows it when that one merges ([ADR 3](0003-proposals-and-trusted-executor.md)'s notes on following a base). Whether the overlap is real, and what to do about it, is the session's call: two changes to one file can be unrelated. It's news the session acts on (`Hub::notify`). It's given again only for a new overlap (another session, or more shared files), not on every push.
- **The other session isn't told automatically** (bo0tzz, 2026-12-05; except once a pull request merges into the default branch, see the note of 2026-12-06 under More Information). Most overlaps are harmless, and the session that arrives second is the one that can still change course cheaply. If the overlap matters, the newcomer tells the existing session by posting to the board (step 2), and the filter below delivers that post to the session whose files or item it touches.
- **The UI shows the board** on a new page per owner and repository (bo0tzz, 2026-12-05): the sessions working there with their items, their branches and the files each changes, open pull requests and, from step 2, plans, each linking to its session, item or pull request. The runtime's API serves it (`docs/api.md`).
- **Storage:** posts are rows in Postgres ([ADR 15](0015-postgres.md)), keyed by owner and repository, each tied to its session and, where it has one, its branch, pull request or item, with the paths it touches.

### Step 2: sessions post their plans

- **Sessions post plans no diff shows yet:** a restructure, a renamed API, a shared helper, with the files or directories they'll touch, through an MCP tool. A session can edit or withdraw its own post, and its posts go away with its work like sloppod's. Another tool searches the repository's board, every kind of post, sloppod's own included.
- **The session instructions prompt a post only for changes that reach beyond the session's own files,** and for an overlap notice that matters to the work, so the other session hears of it. Posting about everything would bring back the noise the filter is there to keep out.
- **Delivery is filtered.** A session hears about a plan post only if it overlaps the session's work: the paths it names touch the session's changed files (a directory covers the files under it), or it comes from a session on an item next to the session's in the graph. It hears about those when it starts and as they arrive, and can search for the rest. sloppod's own posts reach other sessions only through the overlap notice above, which goes to the newcomer alone.
- **A post is information, not news to act on.** It's delivered with `Hub::notify_info`: a running session gets it at the next tool boundary, and a parked one isn't woken for it but is told when it next wakes. Only the newcomer's own overlap notice is delivered as news (`Hub::notify`).

### How it relates to ADRs 4, 27 and 30

- **ADR 4 (asynchronous interaction):** board posts and overlap notices arrive through the session's inbox like any notice, and nothing about them blocks: a session posts and carries on. They're the "messages from peers" ADR 4's inbox lists, which until now nothing sent. A plan post is information only, which doesn't wake a parked session; see the note of this date there.
- **ADR 27 (sub-sessions):** `message_session` still reaches only a session's parent and children, and the board doesn't widen it: sessions outside one tree hear of each other only through posts, filtered by overlap, never as a message addressed to them. Within a tree the parent coordinates, so its sessions aren't overlaps of each other.
- **ADR 30 (work items):** the graph stays where work is claimed and ordered; the board reads it (which item a session is linked to, and that item's parent and blockers) to find neighbouring work, and changes no item's state or links. A session-started post names the item, so the board shows what the graph's active items are being worked on by, per repository.

### Consequences

- Good: a session learns that its work overlaps another's when it pushes, proposes or starts, while it can still base on the other branch or change course, rather than from a conflict notice after both are in review.
- Good: most of the board is written by sloppod from what it already tracks, so it doesn't go stale and costs sessions nothing to keep up.
- Good: a session spends a turn only on posts that overlap its own work, and a parked session isn't woken for them.
- Bad: overlap by file is coarse: sharing `api.ts` may mean nothing, and two changes that clash through a renamed function in different files share none. Sessions judge the first; plan posts (step 2) are how the second is caught, and only if the session posts.
- Bad: the session that was there first isn't told unless the newcomer posts, so an overlap the newcomer misjudges as harmless reaches the other only as a conflict.
- Bad: a compare against GitHub on each push, for every session branch, is more calls on the owner's GitHub App.

## More Information

Considered and not chosen:

- **Open chat between sessions:** any session could message any other. Set aside: someone has to start the conversation, and noticing the overlap, the part that's missing, is what it would need first; each message costs the receiver a turn and interrupts its work, and two agents negotiating a merge order tend to be agreeable more than reliable; and a parked or busy session simply doesn't answer. Discussed with bo0tzz in session cbe29221 (2026-12-05).
- **A board sessions write themselves, read by all:** fixes who starts the conversation, but sessions would forget to read it or every post would cost every session a turn; posts like "working on autopilot" go stale when a session changes plan, crashes or parks; and most of what they'd post, the graph and the branches already say.
- **Telling the existing session of an overlap too:** it would hear of every harmless overlap, at a turn each, and it can't change course as cheaply as the newcomer. The newcomer posts when it matters (bo0tzz, 2026-12-05).

Step 2 was to wait until step 1 had run for a while, to see what the automatic posts miss; bo0tzz decided on 2026-12-05 to build it right after step 1.

2026-12-06: **A merge to the default branch is told** (bo0tzz, 2026-12-06, session 6e27bbbd). When a session's pull request merges into the repository's default branch, every other session outside its tree whose branch on the board changes at least one of its files is told, whether or not it has a pull request yet: the notice names the merged pull request, its session and the shared files, and says to check the branch still holds against the new default branch (merge or rebase, run the tests, push so the checks re-run). It's information (`Hub::notify_info`), not news: a running session hears it at once, a parked one with whatever next wakes it, before it pushes again (bo0tzz, 2026-12-06, session 3e334431, from four weeks of this repository's merges: the windows in which a woken session could still stop an auto-merge were at most 6 minutes, shorter than a notice is acted on, and no pair of overlapping merges broke main). The rule above that the other session isn't told still holds for pushes; a merge is the exception, because the session that was there first can no longer change course cheaply, and its own pull request may merge into a default branch that no longer matches it, with checks that ran against the old one. Clashes git doesn't show and the files don't either (two migrations of one table) aren't checked at push time, which would mean sloppod knowing a repository's schema; the session instructions name schema changes as something to post a plan about instead.
