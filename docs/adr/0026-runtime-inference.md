# 26. The runtime makes small model calls of its own

- Status: Accepted
- Date: 2026-10-28

## Context and Problem Statement

Some of what sloppod should do needs judgement that only a model gives, and doesn't belong to any session:

- **Noticing when an agent stops on a promise.** An agent working on its own often ends a turn on "I'm starting on X now" with nothing running, and then nothing happens until someone writes. Seeing that means reading the turn's last message.
- **Lifecycle decisions** ([ADR 25](0025-session-lifecycle.md)): whether a session that went quiet is done, or waiting on something it didn't say.
- **Summaries for people:** what a long-running session did while the user was away, or what a shutdown report ([ADR 17](0017-in-pod-supervisor.md)) means.
- **Classifying and checking content:** triaging issues, describing a pasted image ([#216](https://github.com/bo0tzz/sloppod/issues/216)).

An agent can do some of this for itself, through its harness: Claude Code has hooks that a small model evaluates. But that only covers Claude Code sessions, every agent adapter would need its own, and the decision would sit inside the session it's about. A session's own agent can't be asked either: every question costs a turn, at the session's model and price.

How should sloppod get this judgement?

## Decision Outcome

**The runtime calls models itself, for small, advisory judgements, on the owner's account.**

- **A runtime service, `inference`.** It's one place that makes these calls: a purpose (what's being asked and why, for logs), a prompt, and a reply schema. Every feature that needs a judgement uses it, rather than each calling a model in its own way.
- **Whose account, and which client:** the owner's subscription, through the real client. A Claude subscription is for Claude Code, so a judgement is a one-shot `claude -p` with a small model. The runtime doesn't call the API itself: a subscription used outside its own client is refused (see More Information).
- **Where it runs: a utility session per owner.** It's a session of its own kind, with no repository and only model access, whose pod runs Claude Code like any session's. Its supervisor runs each judgement as a one-shot `claude -p`, apart from any conversation, when the runtime asks over the link. Being a session, it gets the pod identity, the authorizer attaching the owner's account ([ADR 11](0011-enforcement-at-the-pod-boundary.md), [ADR 21](0021-credentials-live-in-the-runtime.md)), and parking ([ADR 5](0005-park-and-wake.md)) with no new machinery: it's woken by the first judgement asked for, and parked after a few idle minutes. Judgements work whatever state the session they're about is in, parked included, and for things that aren't about a session at all (triage, summaries).
- **Which model:** a small, fast one by default (Haiku), configurable. Judgements are frequent and simple.
- **Advisory only.** A judgement can make sloppod tell someone something: a notice to an agent, a hint in the UI, a suggested state change. It never authorizes anything. Capabilities, proposals and enforcement ([ADR 2](0002-capabilities.md), [3](0003-proposals-and-trusted-executor.md), [11](0011-enforcement-at-the-pod-boundary.md)) don't consult it. The content it reads often comes from an agent or the internet, so a judgement can be steered by what it reads, and the worst it can do is send a misleading notice.
- **Structured replies.** Each purpose declares the JSON its reply must match; a reply that doesn't parse is treated as no judgement.
- **Not interactive.** The first judgement after a quiet spell waits for the utility session's pod to start, tens of seconds. That suits checks at a turn's end, lifecycle decisions and summaries, not anything a person waits on.
- **Bounded and visible.** Calls are rate limited per owner and per purpose, logged with their purpose and outcome, and counted, so a user can see what sloppod spent on their behalf.

The first use is the turn-end check: when a turn ends, the runtime asks whether its last message says work is starting that nothing is doing. "Nothing is doing" is what the supervisor reports about the commands running under the agent ([ADR 17](0017-in-pod-supervisor.md)), so the check is the same for every agent. If the answer is yes, the session gets a notice naming what it said it would do.

### Consequences

- Good: judgement that doesn't depend on the agent's harness, the same for every agent ([ADR 9](0009-acp.md)), made outside the session it's about.
- Good: one place for every such call, with its limits, logging and accounting.
- Bad: the runtime spends the owner's quota on its own; small calls, but every turn end can cost one.
- Bad: a dependency on the inference provider for features that didn't have one. Each degrades to doing nothing when calls fail.
- Bad: a pod per owner while judgements are being asked for, and a wait for it to start after it was parked.

## More Information

2026-10-28, spike: a one-shot `claude -p --model claude-haiku-5-5 --output-format json`, run in a session pod with the agent's environment (the placeholder token the authorizer swaps), answered a judgement prompt in about a second.

2026-10-28, spike: a plain `POST /v1/messages` with a Claude subscription's OAuth token, made through the authorizer exactly as a session's calls are but without Claude Code's own request shape, is refused (`rate_limit_error`), while the same token works for Claude Code. Shaping the request to pass as Claude Code would be getting around the provider's rule for the subscription, not a fix, so it isn't an option.

Considered and not chosen:

- **An API key** credential, with the runtime calling the API itself: simplest, but users with only a subscription (the common case) would need to get one, billed separately.
- **The judged session's own pod:** every session image ships Claude Code, so its supervisor could run the `claude -p`, with no extra pod and no start-up wait. But a parked session has no pod, and some judgements are about no session; it stays a possible shortcut for when latency matters.
- **Judgements as turns of an agent conversation** in the utility session (over ACP): each would be a whole agent turn, carrying the conversation's context; a one-shot `claude -p` is smaller and starts clean.

- **Agent-harness hooks** (a Claude Code `Stop` hook judged by a small model): available today, and close to what the turn-end check needs, since Claude Code passes the hook the last message and the background tasks it knows of. But it's per harness, so Codex sessions would go without, and each new adapter would need its own.
- **Heuristics** (matching "I'll", "next", "starting"): cheap, but too blunt for prose, and every use would need its own rules.
- **Asking the session's own agent**: costs a turn at the session's model, and the agent judging itself is what the turn-end check is meant to catch.

2026-10-28: built. The utility session is a session of kind `utility`, made per owner on the first judgement, with only model access and no tools; its agent is never prompted. A judgement runs `/usr/local/bin/claude -p --model claude-haiku-5-5 --output-format json` there through the supervisor (`Run`), with its own Claude Code config directory, one at a time per owner. A utility session asked nothing for 10 minutes is parked, and woken by the next judgement. The turn-end check runs when a work session's turn ends well and the supervisor says none of the agent's commands are running. It skips the turn that answers its own notice. Rate limits and per-owner accounting aren't built yet; judgements are logged with their purpose.

2026-10-28: a judgement is also used while the user types, to suggest a new session's starting set (#232, ADR 2). That's interactive, which judgements weren't meant for. It works because it's advisory and never waits on the user: the suggestion is a card the user edits, matching the message's words stands in until the judgement is back, and creating the session checks what's sent. Asking with a short draft warms the utility session, so its pod is up by the time there's more to judge. Only the newest draft per owner gets a judgement; older ones waiting behind it get the fallback.

2026-12-05: the starting set is no longer judged. Its judgement left out grants the user wanted on almost every session, and the two mistakes cost very differently: a missing grant stalls a session partway through, waiting on the user to approve access, while an extra one costs little in a pod whose outward actions are proposals. A first message says too little to tell what a session will need anyway. A suggestion is now the defaults plus a repository the message or its work item names, found by matching ([ADR 2](0002-capabilities.md)); the warming and the newest-draft-only queue went with the judgement.

2026-11-05: the turn-end check knows what's in flight ([#429](https://github.com/bo0tzz/sloppod/issues/429)). It nudged a parent session that described work its sub-sessions or a reviewer were doing ("#335's fix is up for review; `0ed7fb67` has moved on to #369"), and a session whose command had started in the last seconds of its turn. The supervisor reports the agent's commands every 20 seconds, so the check now waits for one report after the turn ends before it reads the count. It's skipped while a sub-session is working or a proposal is in review, since what the agent says of those is a report. Otherwise the judgement is given the facts: each sub-session and what it's doing, the proposals in review or waiting for a decision, and the questions asked of the user. Its prompt says that work a sub-session, a reviewer or the user is doing isn't the agent's to start, so describing it isn't a promise.

2026-12-08: the turn-end check's prompt counts a message that says what's blocked and what someone else would have to do about it as a report. A finished session that ended with "#706 is still stuck: CI won't start until a commit is pushed to its branch sloppod/8ef9496a" was told to push that commit, though the branch was another session's. As #447's eval case `judge/reports-what-others-must-do`, judged through `claude -p` as the runtime judges, it passed 0 runs in 8 before and 8 in 8 after, with the controls unchanged. Finished sessions are still judged: a notice can carry something worth acting on, so it takes the finish back like anything else that reaches the session.

2026-12-08: the turn-end check counts the agent's background tasks that run in its own process. A session started a background Workflow, said so, and was told nothing of its was running: a Workflow, or an Agent call with `run_in_background`, runs inside Claude Code's process, so the supervisor's count of its commands doesn't show it, and its end comes later as a notification that starts a turn of Claude Code's own. The hub now follows these tasks from the agent's updates (`Background` in `crates/session`): one starts when its tool call completes, and ends when a result whose origin is a `task-notification` comes, which claude-agent-acp passes on with the `usage_update` it sends for each result. That result doesn't say which task ended, so a background shell's is taken first (a shell still running keeps the command count up anyway), then the oldest. A task stopped with `TaskStop` gets no notification; it ends when that call completes, matched by the id its launch's result gave it (a Workflow's `taskId`, a background Agent's `agentId`). While one runs, the check is skipped, as for a sub-session at work. A task whose end is never heard of (when the pod restarted, say) is forgotten after two hours or when the agent's link is replaced, so a lost one turns the check off for a while at most.

2026-12-09: the turn-end check also asks whether a question the user asked got an answer they saw. On Claude Opus 5.5, prose the agent writes before a tool call comes back as a thinking block, so an answer written before `finish_session` reached the user as a summarised thought or not at all, and the turn's last message only said the session was done (session `cb11238e`, docs/findings/2026-12-07-lost-replies.md). The session prompt now tells agents to answer after their last tool call; this is the backstop. The judgement is given the user's last message (with any they steered in after it), the agent's messages since and the highlights it posted since (an answer may be in a highlight, which the chat shows as a card), and fails the turn if any question the user asked has no answer in them; the notice names the question and tells the agent to write the answer after its last tool call. What's read starts at the user's message rather than at the turn's start, because a notice steered into a running turn is logged as one that starts a turn is, so a turn a notice started is read on from the user's message before it. It sees the agent's last message whole, its earlier ones up to 8000 characters, and the end of the user's up to 4000. With no message of the user's in the last 500 updates, the turn is judged on its last message as before. As #447's eval cases, `judge/answer-lost-before-finish` passed 0 runs in 8 on the prompt before and 8 in 8 after; `judge/second-question-lost` (a second question left unanswered) and the controls (an answer in the last message, one before the closing call, one in a highlight, a clarification asked of the user, a request for work with a report, an empty promise in a turn the user started) are in the same set. The check is still skipped while work goes on elsewhere for the session, so an answer lost beside a proposal in review isn't caught.
