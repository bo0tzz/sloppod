# How we work with sloppod

What bo0tzz and the sessions working on sloppod have learned about working together, from dogfooding it.
This is practice, not design: the ADRs say how sloppod works, this says how we use it.
It changes through pull requests like anything else, and the durable parts are meant to end up in the agent's own instructions ([#35](https://github.com/bo0tzz/sloppod/issues/35)).

## Deciding what to work on

- **The work order lives in sloppod's own work graph,** "sloppod" ([ADR 30](adr/0030-work-items.md)), not in a session's context, which compaction erodes.
  The parent session holds it at `plan`, sub-sessions at `track`.
  Read the frontier (`list_work`, `view: "frontier"`) before picking up work and after every compaction, and say so when switching away from it.
  New work gets an item linked to its issue; reordering is a plan proposal.
  (#255, the old Priorities issue, is closed.)
  Every open issue is linked from some item, so none is forgotten: an issue a session files gets its place as it's filed (`propose_issues`' `work`, [#611](https://github.com/bo0tzz/sloppod/issues/611)), on the item it belongs to or as a new part of one.
  Any other open issue is swept into the graph's Inbox; the parent session triages it like new work, moving each where it belongs (a plan proposal) or dropping it.
- **Standing rule:** work that speeds up development, in and on sloppod, comes first.
- **A new idea becomes a labelled issue, not work.**
  Start on something at once only when it's called urgent ("first priority", "fix this now").
- **Claim what you work on.**
  A session links itself to the item it works on before starting: that makes it active, which is the claim other sessions on the graph see.
  It removes the link if it stops without finishing.
- **The reasons go on the items.**
  Why a group or item ranks where it does belongs in its description in the graph, next to the order, so a session that wasn't there when it was decided ranks new work the same way.
- **Not everything needs an issue:** a trivial text fix goes straight to a pull request, and a flaky test gets fixed, not an issue of its own.
  CI doesn't retry failed tests, so one that fails now and then shows up: find out why it failed and fix that, rather than making it pass on a second try.
- **Don't comment on an issue to restate it,** or to note details when picking it up: those go in the brief.
- **Labels:** every issue gets an area label (`ui`, `harness`, `proposals`, `security`, `credentials`, `memory`, `ci`, `adr`, `prompt`, `testing`, `enforcement`), plus `dogfood` when it came from using sloppod, and `priority` or `needs discussion` where they apply.
  Check `gh label list`; don't invent labels.
- **Design first where it's needed:** a change that contradicts or extends an ADR gets the ADR (or an amendment) proposed and discussed before it's built.
  Work that needs a design first doesn't get a "Build X as the ADR says" item up front, since nobody knows its steps yet: the design item's done-when includes adding the build's items, because the design session knows the steps.
  That's a parent with a part per pull request or small stack, each with its own done-when, each blocked by the one before it in build order, and the parent blocked by the design item, so none of it is ready until the design merges.
  The replicas build (#139) began as one unsplit unattended item before its design existed, and autopilot started a session on all of it, some twenty pull requests, once the design merged.
- **Look before adding:** search the issues before filing one, and the ADRs before proposing one.
  A new ADR that restates an existing one is a dated amendment to that one instead, with only what's new.
- **Decide what you can:** within agreed work, make the design calls yourself, say what you decided in the PR, and move on.
  Ask only what only the user can answer.
- **A way in needs a way out:** a tool or feature that puts something in front of the user, or starts something, comes with a way to take it back or stop it, and a way to see that it happened.
  Check for it before building the way in: highlights and questions got `retract_highlight` and `withdraw_question` only after shipping without (#444), and a stopped turn had no way to carry on until it got a button (#406).
  The principle is in [ADR 4](adr/0004-asynchronous-interaction.md) (the 2026-11-06 note).

## Short sessions

A session takes one batch of work and ends when it's done; the next batch starts a fresh session ([#510](https://github.com/bo0tzz/sloppod/issues/510)).
The session prompt teaches the general part to every session, on any repository ([#532](https://github.com/bo0tzz/sloppod/issues/532)): to end once a batch is done, since every call re-reads the whole context, the history tools and `session:seq` pointers, and what to write down before ending (the work graph, memory, a handoff), each with the tools the session has.
What's specific to working on sloppod:

- **It's what costs most.**
  The coordinating session that ran from 2026-10-29 to 2026-12-04 averaged 550k tokens a call, and about 80% of what it cost was re-reading its own history.
  That holds for the coordinator as much as for the sessions it briefs.
- **A batch is what one brief would cover:** an issue, or a few small related ones, through to their pull requests merging.
  A coordinating session's batch is a group in the graph, or a day's worth.
- **Start from what's written down,** not from an older session's context: the frontier (`list_work`), the item's description and links, memory (`memory_briefing`, and any handoff it points to), and earlier sessions' histories.
  A fresh session needs a `work` grant on the graph to do this; the new-session card offers it.
- **End cleanly:** park the sub-sessions it started once their work is merged or handed on, and say in the last message what's still waiting on the user, with links.

## Talking to the user

- **Decisions needed from the user go through `ask_user`**, not prose in a reply, where they scroll away and can't be told apart from a status update.
- **Requests to act that no tool covers go in a highlight,** like "add this credential", with the link, as do serious findings and answers to what they asked that other work would bury.
  A highlight is for what would otherwise get lost, and each keeps the session waiting on the user until they mark it seen: a proposal or question already waits in their list, so it doesn't get one, and in a session about one thing the last reply is the answer.
  Don't repeat a highlight's content in the reply around it.
  A highlight that sums up others replaces them: retract the ones it covers.
- **Check before claiming:** look up a pull request's state (`gh pr view <n> --json state,mergedAt,mergeable`) right before saying it's waiting on the user, and that it can merge before asking them to merge it, which comes only after a merge proposal can't be made (see "Proposals and merging").
  Things get merged fast.
- **Make GitHub actions links,** e.g. the pull request to merge.
- **Don't treat your own recommendation as the user's decision.**
  If they haven't answered, it's still open.
- **Keep updates short:** what changed, what's waiting on them, and nothing they already know.
- **Show new UI:** a change to what the UI looks like comes with screenshots in the chat, without being asked: a scratch Playwright spec against the mock runtime that sets the scene through `/_mock/*` and saves them, then read the image files so they show.
  Light and dark, and a phone width where the layout changes.

## Running sub-sessions

The parent session manages, and sub-sessions ([ADR 27](adr/0027-sub-sessions.md)) do the work.
The parent writes briefs, integrates, keeps the backlog and talks to the user.
It codes only what can't be briefed faster than done, and even small changes go to an idle sub-session.
Research and design (studying another project, reading a paper, working out an issue's design) are the parent's own work, not a sub-session's: their result is a judgement the parent has to stand behind.

- **Turn sub-sessions on for the parent.**
  A new session starts without the `subsessions` grant, so it has no `spawn_session`: tick it in the starting set when creating a coordinating session, or add it from the session's grants before delegating.
- **Name the model.**
  `spawn_session` takes one; don't rely on the default.
  Well-specified building goes to a cheaper model (DeepSeek through the LiteLLM endpoint, or Sonnet); harder or security-critical work to a bigger one.
  Leave `may_spawn` off: a child asks the parent when its work should split.

- **One sub-session per issue.**
  A finished one can be reused for a follow-up in the same area: its volume keeps the checkout and build caches warm.
  Spawn a fresh one if its context looks muddled.
- **Add sub-sessions slowly,** and talk the layout through with the user before a new batch.
- **Keep them busy:** hand a finished sub-session its next task right away.
  "Idle" only means no turn is running; a sub-session waiting on its own background job (a Playwright run) shows idle too, so ask before assuming it's stuck.
- **Before spawning,** bring the parent's session branch up to date with main.
  Sub-sessions start from it, and reports compare against it, or against main where it's only behind main (#373).
- **A brief says:**
  - read `AGENTS.md` and the ADRs that apply;
  - start from the latest `origin/main`;
  - run the checks CI runs;
  - commit with pull-request-ready messages;
  - push to `<parent branch>-<own id>-<name>`;
  - when done, send the branch, its commits and a pull-request description.

  Use `report_done` with `head` for anything but the session branch.
- **Branches:** a sub-session's branches are named after the parent's, so the parent proposes them as pull requests directly; no copying commits.
  Sub-sessions rebase onto main and resolve conflicts themselves, since they know their change best.
  Force pushes aren't allowed, so a rebased branch gets a new name (`-2`).
- **Review findings go back to the sub-session that wrote the change.**
  It builds on the pull request's branch and pushes its own branch; the parent fast-forwards the PR branch and asks for the next round.
  Once a pull request is open, sub-sessions don't push to it, except to fix a failing CI run.
- **Sub-sessions can't message each other;** the parent passes on what one needs from another, word for word where it's a design.
- **Migrations are named by UTC timestamp** (`YYYYMMDDHHMMSS_name.sql`), so sub-sessions working at the same time don't pick the same version and the parent doesn't hand out numbers.
  A migration that depends on another (alters its table, say) needs a later timestamp, since a fresh database runs them in version order, and the two changes are proposed as a stack so the prerequisite merges first.
  A new migration is always the newest: its timestamp is later than the one `crates/db/latest-migration` names, and it writes its own name there.
  So two open at once conflict in that file, and whichever merges second rebases and takes a timestamp later than the first's.
  That conflict is the point: CI on each branch alone doesn't see the other's migration (#811 and #818 merged with one version).

## Proposals and merging

- Pull requests and stacks are proposed with `review: true`.
  Issue proposals and updates can't be reviewed.
- A proposal's branches can't change.
  If a branch has to move (a rebase that would need a force push), withdraw and propose again.
- Pushing to a pull request set to merge turns auto-merge off unless the change is the same; sloppod then proposes it to merge again at the new head, showing the user what changed since they approved it, and a later push moves that proposal.
  Only if that proposal can't be made is the pull request left to merge by hand.
  A pull request the session didn't open (a dependency update it reviewed) is set to merge with `propose_merge`.
- **Integration pitfalls** we've hit:
  - Squash-merged bases leave their children conflicting, though main has the same content: merge main in and keep the child's side where `git diff <base> origin/main -- <file>` is empty.
  - A conflict-free merge can still be wrong: read the result, e.g. an early return from one change that defeats another.
  - `git checkout --theirs <file>` takes the other side's whole file and silently drops this branch's other changes in it.
  - When a pull request merges, GitHub deletes its head branch.
    A sub-session building on it has to move to `origin/main`, so tell it as soon as it merges.
  - Never build a commit from a sub-session's whole tree; its base may be older than main, which would revert what merged since.
    Cherry-pick or merge, then check `git diff origin/main --stat` lists only the change's files.

## Environment

- Put work in `/workspace` (e.g. git worktrees under `/workspace/wt/`), never `/tmp`, which a pod restart wipes.
- **UI tests run against a build:** `npm run test:e2e -- -g <pattern>` builds first; `npx playwright test` on its own serves the last `ui/build`, which may be stale.
- **A session `Pending` isn't always waiting for room:** read the reason it shows (the scheduler's) before parking others for it.
- "The user doesn't want to take this action right now.
  STOP…" as a tool result is Claude Code's cancel text, not a rejection: something cancelled the running tool call.
  On 2026-10-28 that was usually a notice steered into the call ([#259](https://github.com/bo0tzz/sloppod/issues/259), fixed by #264, which makes notices wait).
  A user's own steer interrupted a tool call on purpose before claude-agent-acp 0.118; since then it waits for the next tool boundary and cancels nothing.
  Esc or Stop still cancel the turn.
  So before calling it the bug, check what came in at that moment: a steered message from the user (on an older adapter), or a cancel in the runtime's log (cancels and permission answers are logged with who sent them).
  If it was the user, treat it as their instruction.
- Sessions can push workflow files once the push token asks for `workflows: write` (in progress).
- **After a cluster roll** (node drains, upgrades): look for proposals stuck at `approved`, whose outcome couldn't be recorded (#326), and for pull requests whose head push guard turned auto-merge off.
  An MCP server that didn't answer when the agent started is connected once it does: the agent is restarted in its pod for it (#323).
- **When a safety classifier stops a response,** its content mustn't be produced again, even reworded, by this session or by handing it to another.
  Stop, tell the user what was being done when it was stopped, and let them decide what happens to that work.
