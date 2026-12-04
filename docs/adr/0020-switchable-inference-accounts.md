# 20. Inference accounts can be switched under a running session

- Status: Accepted
- Date: 2026-10-26

## Context and Problem Statement

A session's agent uses a model account: a subscription or an API key. We want to change which account a running session uses without disturbing it. Reasons include:

- an account hitting its usage limits
- separating work and personal use
- rotating or revoking an account

## Decision Outcome

The account is chosen by the runtime for each request, so switching is invisible to the agent.

- **It falls out of credential injection.** The agent only ever holds a placeholder, and the authorizer attaches the model credential to each request ([ADR 11](0011-enforcement-at-the-pod-boundary.md)). Pointing a session at another account changes what the authorizer attaches to the next request. There's no restart, and the agent doesn't notice.
- **Choosing an account:** the session's `model:<provider>` grant ([ADR 2](0002-capabilities.md)) names a set of accounts and a policy:
  - an explicit choice by the human
  - a per-project default, e.g. the work account for work projects
  - a failover order
- **Failover:** model API traffic uses Envoy's `ext_proc` filter instead of only `ext_authz`, so the runtime also sees response headers. When an account returns a rate-limit or usage-limit response, the runtime switches the session to the next account in its policy. The agent's own retry then goes out on the new account.
- **Usage accounting:** the same response path gives per-session and per-project usage, from rate-limit headers and, optionally, the usage figures in response bodies.
- **Limited to one provider.** Switching between accounts of the same provider is seamless. Changing provider (e.g. Anthropic to Bedrock) changes the agent's own configuration, so it's a restart ([ADR 6](0006-self-reference.md)) that keeps the same transcript.

### Consequences

- Good: hitting a usage limit doesn't stop work, and which account pays for what is a policy, not a per-session setup.
- Bad: the provider's prompt cache is per account, so the first request after a switch is uncached: slower and more expensive.
- Bad: anything the agent CLI loads from the account at startup can be stale after a switch until the next restart. For Claude Code that includes the plan tier, organization policy limits, remote settings and model access.

## More Information

Untested: whether Claude Code tolerates the account behind its injected token changing mid-session. The spike: run a session through the authorizer, switch the injected token between two accounts between turns, and check that the conversation continues and what startup-derived state goes stale.

Cilium's Envoy build includes `envoy.filters.http.ext_proc` as well as `ext_authz`, so the response path needs no other proxy.

2026-10-28: usage is first tracked per credential without the response path ([#140](https://github.com/bo0tzz/sloppod/issues/140)). The authorizer still only sees requests, so the limits come from where they're reported instead. Claude Code reports a subscription's rate-limit windows in its `usage_update`s, which the runtime keeps under the session owner's default Claude credential. For a ChatGPT login, codex-acp reports nothing, so the runtime reads ChatGPT's usage endpoint itself every five minutes, with the login it holds. Each credential's latest windows are kept in the database and shown as meters in the UI's sidebar. Failover can build on the same record once the response path exists; per-session and per-project usage still needs it.

2026-10-29: accounts are chosen per grant ([ADR 29](0029-grants-name-their-credential.md), [#276](https://github.com/bo0tzz/sloppod/issues/276)). A session's `model` (or `codex`) grant names an ordered list of the owner's accounts, filled with all of them, the default first, when it's made, and the authorizer attaches the first. The owner switches a running session by putting another account first in its grants list, and its next request goes out on that account, as above; usage limits and the waits for them follow the account in use. Changing the default no longer moves running sessions.

2026-10-29: failover is built without the response path ([#252](https://github.com/bo0tzz/sloppod/issues/252)). The "failover order" is the grant's ordered list of accounts (ADR 29). The runtime learns of a limit where it already does for the wait for a reset ([#251](https://github.com/bo0tzz/sloppod/issues/251)): the agent's turn failing on it, or a quota saying the account is limited. It then attaches the next account that isn't limited from the next request, and has the session carry on at once instead of waiting; the agent's failed turn isn't retried by the agent itself, so the runtime prompts it to carry on, saying which account it moved to. With every account limited, the session waits for the earliest reset. `ext_proc` would let it switch on the refused response itself, before the turn fails; that's still open.

2026-11-07: a third kind of provider, an Anthropic-compatible endpoint the owner runs or uses ([#461](https://github.com/bo0tzz/sloppod/issues/461)): a LiteLLM proxy in front of other providers, or a model served in the cluster. It's an `endpoint` credential (base URL, the models it serves, and its key), and each of its models is offered wherever a model is chosen, named `endpoint:<credential>:<model>`. Claude Code runs on one with `ANTHROPIC_BASE_URL` pointed at the runtime, a placeholder token, and the model set for its own background calls and its subagents' aliases too, or it would ask the endpoint for Claude's. A session on one holds an `endpoint` grant that follows its model. Moving a session between Claude and an endpoint's model is the change of provider above: the agent starts again, on a new pod, and resumes its conversation.

The endpoint is reached through the runtime, on the sessions port's `/inference` route, the way memini is, rather than through the egress listener. An endpoint in the cluster is usually a Service speaking plain HTTP (LiteLLM on port 4000), which the TLS-terminating listener can't front, and Cilium's `toFQDNs` doesn't reliably match a Service's virtual IP, so redirecting it would need a route of its own per Service. Through the runtime it works for any address the runtime reaches, in the cluster or on the internet, HTTP or HTTPS, with no egress change: the runtime identifies the session, lets only inference through, swaps the placeholder for the endpoint's key, and streams the answer back with only an idle timeout. The cost is that the runtime is in the path of those answers: a restart would cut them, so a stopping runtime refuses new ones and lets those in flight finish for up to a minute, and Claude Code tries a cut answer again. Usage limits and failover stay Claude's and ChatGPT's: an endpoint's refusals fail the turn with its own error.

2026-11-07: spend on endpoint models is shown ([#461](https://github.com/bo0tzz/sloppod/issues/461)). The endpoint prices calls, not sloppod: every five minutes the runtime reads each key's spend and budget from LiteLLM's `/key/info`, with the key itself, and shows running dollars per session (its own virtual key's) and per user next to the quota meters. A budget per session from the user's settings becomes each new virtual key's `maxBudget`, which LiteLLM enforces. Per-session usage for Claude and Codex still needs the response path above.

2026-11-08: a change of provider applies at the session's next message. Picking an endpoint's model, or Claude's from one, restarted the agent at once, under a user who was only looking at the choices. Now the pick is checked and recorded as the session's `pending_model`, shown as applying to the next message, and the move (model and grant together, the agent started again on a new pod) is made when the next prompt arrives, before it's sent. The move is still made whole or not at all: if any part fails, everything is put back, the pick is dropped and the message fails unsent rather than running on a model the user didn't expect. A change between the agent's own models stays immediate, since the agent makes it without a new pod.

2026-12-04: graph autopilot's sessions don't fail over ([#543](https://github.com/bo0tzz/sloppod/issues/543), [ADR 32](0032-graph-autopilot.md)); designed, not built. A run fills one account's windows, which the owner has handed over until the time they picked; moving its sessions to another account when it's limited would spend one the owner didn't hand over, and keep the run going past what it was paced for. So each session a run starts has a model grant naming only the run's account, and on a limit it waits for the reset (#251) as a session with every account limited does. The owner can still put another account in its grants list by hand, as for any session.

2026-12-05: built with autopilot's first step ([#543](https://github.com/bo0tzz/sloppod/issues/543)). The account a run hands over is a Claude account, with one of Claude's models, or one of the owner's own endpoints with one of its models; a run's session on an endpoint has only the endpoint's grant, and no `model` grant to fall back on. ChatGPT logins (Codex sessions) and the LiteLLM operator's models aren't offered yet.
