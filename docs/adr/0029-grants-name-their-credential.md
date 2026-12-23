# 29. Every grant names the credential it acts with

- Status: Accepted
- Date: 2026-10-28

## Context and Problem Statement

A grant says what a session may reach ([ADR 2](0002-capabilities.md)). It doesn't say as whom. Every capability uses "the owner's one credential of that kind", the default ([ADR 21](0021-credentials-live-in-the-runtime.md)):

- `model` uses the default Claude account;
- `codex` uses the default ChatGPT login;
- `memory` uses the default memini;
- `github` and `repo` use the GitHub App.

That's fine with one credential of each kind, and it breaks as soon as there are more:

- **Several accounts of a kind** ([#276](https://github.com/bo0tzz/sloppod/issues/276)): two Claude accounts, or a work and a personal ChatGPT login. Today a session uses whichever is the default when it asks, and usage and limits are kept under the default even when another one was used.
- **Acting as a person** ([ADR 28](0028-acting-as-the-owner.md), [#54](https://github.com/bo0tzz/sloppod/issues/54)): a personal access token is a different identity from the App, with different reach. ADR 28 made it a capability of its own, `as-owner`. But the owner may add more than one token, for different accounts or narrowed to different repositories, and "the owner" doesn't say which.
- **Falling back** ([#252](https://github.com/bo0tzz/sloppod/issues/252)): when one account hits its limit, another could be used. That's a choice of credential, and today nothing records it.

These are one question: which credential a grant acts with.

## Decision Outcome

**A grant names the credential it acts with.** Credentials are the identities a session can act as. A grant binds a capability, its scope (a repository, a namespace) and, where it matters, the operations it covers, to one of the owner's credentials.

- **Grants carry a credential.** A grant's params gain `credential`, the id of one of the owner's credentials of a kind the capability takes:
  - `model` takes a Claude account;
  - `codex` takes a ChatGPT login;
  - `memory` takes a memini;
  - `github` and `repo` take a GitHub App or a GitHub user token (`github-user`).

  Capabilities without a credential, like `packages` and `docs`, don't change.
- **The default is filled in when the grant is made, not when it's used.** A starting set ([ADR 2](0002-capabilities.md)) names no credentials. Each grant gets the owner's default of its kind when it's made, and keeps that credential until the grant is changed. Making another credential the default changes what new grants get, not what running sessions use. That's what "default" means from now on, as [#276](https://github.com/bo0tzz/sloppod/issues/276) asks.
- **The owner sees and changes it.** The session's grants list shows each grant's credential by name ("model: Claude, work account"). The owner can switch a grant to another credential of the same kind, the way they narrow or extend it. Switching the model's credential mid-session is the account switch of [ADR 20](0020-switchable-inference-accounts.md).
- **Usage follows the credential.** Quota observations, usage limits and the waits for their reset are kept per credential, the one the session's grant names ([#263](https://github.com/bo0tzz/sloppod/issues/263), [#251](https://github.com/bo0tzz/sloppod/issues/251)).
- **Acting as a person is a credential, not a capability.** ADR 28's `as-owner` becomes a `repo` grant whose credential is a `github-user` token. The rules ADR 28 set for it apply to every grant whose credential is a person's identity rather than a service's:
  - its grant policy is always `ask`;
  - it's never in a starting set, and never inherited by a sub-session ([ADR 27](0027-sub-sessions.md)) (since 2026-10-29: inherited only to read and push the child's own branches, below);
  - a standing approval only covers it if it names that credential;
  - every request made with it is logged with the session and grant.

  What the token reaches is the upper bound, checked when the grant is made. The grants decide what a session actually reaches.
- **An identity does the whole of what it's granted.** A `repo` grant's credential is used for every operation the grant covers on that repository: reads, pushes, and the proposals executed there ([ADR 3](0003-proposals-and-trusted-executor.md)). That includes enabling auto-merge on a pull request it opened. The App isn't involved in what a person's token does, and the reverse holds too. Proposals say who they act as ("opens as bo0tzz").
- **Operations can be split later.** A `repo` grant covers a set of operations (`read`, `push`, `propose`). The direction is that each operation on a repository can have its own credential: push as the owner, open pull requests as the App. For now one grant names one credential. A session that should push as the owner while its proposals still open as the App holds two grants, with different operations.

### Consequences

- Good: several accounts of a kind work without special cases. Each session uses the one its grant names, and usage, limits and fallbacks follow it.
- Good: acting as a person needs no capability of its own. It's the same grant controls, with stricter rules for person-held credentials.
- Good: what a session acts as is visible and changeable per grant, instead of hiding behind a global default.
- Bad: every reader of a grant now resolves its credential, and a deleted credential leaves grants pointing at nothing. Those grants stop working, are shown as broken, and the owner switches them to another credential.
- Bad: grants made before this have no credential. They're migrated to the owner's current default of each kind.

## More Information

To decide before building:

- **A credential, or a role that maps to one?** A grant could name a role ("work GitHub", "personal Claude") that the owner points at a credential. Then replacing an expired token is one change, not one per grant. But it adds a level of indirection to every grant, and roles would need their own management. Leaning towards credentials directly, plus "replace this credential's secret" (a new token for the same credential) for renewals.
- **Fallback (#252):** a grant naming an ordered list of credentials, or a per-owner rule. An ordered list on the grant keeps it visible where the decision is made.
- **Does the App become a grantable identity too?** Today the App is the implicit credential of `github`. Under this ADR it's explicit, so a repository could be "this PAT only". That falls out of grants naming credentials. The open part is whether to show it that way in the UI.

The order of work: the GitHub half first (a `repo` grant with a `github-user` credential: [#54](https://github.com/bo0tzz/sloppod/issues/54)), since that's where a second identity is needed now. Then the model and codex credentials per grant, with [#276](https://github.com/bo0tzz/sloppod/issues/276).

2026-10-28: the GitHub half is built. A `repo` grant can name one of the owner's `github-user` tokens. The authorizer uses it for git and reads on that repository (#301), and proposals there are read and carried out with it, with the identity fixed when they're proposed. The agent asks with `request_owner_identity`, a proposal kind of its own that no standing approval covers (approving picks the identity, which is a person's call; stricter than the rule above until standing approvals can name a credential), and the user picks the token when approving. Still to come: commit authorship. Commits made in the pod still name the App's bot as their author.

This supersedes ADR 28's `as-owner` capability, but not its rules or reasoning, which are the rules for person-held credentials above.

2026-10-29: "never in a starting set" means never *suggested*. A new session's starting set can be given as grants (`POST /sessions` with `grants`), and a repository grant there can name one of the owner's tokens. That's the owner choosing it, as in the grants list. The judgement that suggests a starting set never picks a credential.

2026-10-29: GraphQL reads use the owner's token when they name only repositories granted with it, and the token is narrow (below) ([#340](https://github.com/bo0tzz/sloppod/issues/340)). Its path, `/graphql`, names no repository, so until then GraphQL always read as the App, and a session whose grants all name a token read it unauthenticated, which GitHub refuses. The authorizer now parses the query for its `repository(owner:, name:)` lookups, at any depth and in every operation and fragment, with owner and name taken from literals or the request's `variables` (`gh` passes them as variables). The token is attached when there is at least one, all are granted with the same token, and every root field is such a lookup. Anything else reads as the App, as before: a query that reads `viewer`, `search` or `node(id:)` from the root, which would reach whatever the token reaches; a lookup whose owner or name it can't tell; a repository granted as the App, or with another token, or not at all. REST is unchanged: a path naming a repository granted with a token reads with it.

Parsing bounds where a query starts, not where it goes. GraphQL's graph is connected: from a granted repository, a query can follow its owner, its forks or a pull request's author to other repositories the token reaches. So GraphQL also needs a narrow token, one that reaches nothing the session isn't granted with it. The token's recorded reach (the repositories listed when it was last read) must be complete (`more_repositories` false), and every repository in it must be granted to the session with that same token. With any other token, GraphQL reads as the App, which can't read repositories only the token reaches. `gh`'s GraphQL commands then fail on those repositories, and the agent reads them over REST (`gh api repos/...`), where the path names the repository and the token is used. The grants decide reach, so a token that reaches more than them isn't used where the request can't be bounded. The recorded reach is as of when the token was last read from GitHub: when it was added, or read again since (the 2026-12-10 note below). Parsing deeper, following what a query can reach from each lookup, could relax this later.

2026-10-29: "never inherited by a sub-session" becomes "inherited only to read the repository and push the child's own branches" ([#393](https://github.com/bo0tzz/sloppod/issues/393)). A session acting on a repository with the user's token, on one where the GitHub App isn't installed, spawned a sub-session. The child got the grant without the token, so it acted as the App and couldn't push its branch or even report it. Now a child's grant of such a repository keeps the parent's token, narrowed to two of the operations this ADR anticipated: `read` (clone, fetch, REST reads that name the repository) and `push` (its own branches, `<parent branch>-<child>`, which the authorizer enforces ref by ref). The grant records that as `operations: ["read", "push"]`; a grant without `operations` covers everything, as before.

- Not `propose`. The child's outward proposals on that repository are refused when they're made, and again if one is carried out. Its report isn't outward, so it goes through, and the parent proposes the work. A reviewer of the report (or of any proposal on a repository its author reads with a token) reads the repository with the same token, limited to `read`.
- A parent grant that already lists its operations passes on only `read` and `push` of them, never more.
- Not GraphQL with the token. The narrow-token rule (above) only counts grants in full, so a child's GraphQL reads there use the App's token, and it reads over REST.
- This is attenuation ([ADR 2](0002-capabilities.md)): the child can push nothing its parent couldn't already, and its pushes land where the parent integrates them. The token's other rules still hold: it's never suggested in a starting set, and every request made with it is logged with the session and grant.

A repository grant whose identity can't reach its repository is pointed out when the grant is made: the App isn't installed there, or the token's recorded reach leaves it out. For now that's when a sub-session is spawned, in the tool's result. Granting through the API, a starting set or `request_repository` already refuses such a grant.

2026-10-29: the model half is built ([#276](https://github.com/bo0tzz/sloppod/issues/276)). A `model` or `codex` grant names an ordered list of the owner's accounts of its kind, `params.credentials`, rather than one: the shape fallback ([#252](https://github.com/bo0tzz/sloppod/issues/252)) needs, which this ADR leaned towards above. When the grant is made it lists all of the owner's accounts of the kind, the default first, and keeps the list until the owner changes it. That's done where every grant is stored, so starting sets, grants from the grants list, review sessions and the rest all get it, and a sub-session's copy keeps its parent's list. Existing grants were migrated the same way.

- The authorizer attaches the first account on the list that still exists. One deleted is skipped; a grant whose accounts are all gone is refused with a message saying so, until the owner gives it another. A grant made before the owner had an account of the kind names none and uses the default.
- Usage follows it: Claude Code's `usage_update`s are kept under the account the session's grant uses, every ChatGPT login is polled (not just the default), and a session waiting for a usage limit waits for its own account's reset.
- The grants list shows each model grant's accounts by name, the one in use first, and the owner reorders ("Use first"), removes or adds them. Putting another first is ADR 20's switch: the next request goes out on it, and a session waiting for the old account's limit follows the new one's.
- The runtime's judgements ([ADR 26](0026-runtime-inference.md)) always use the owner's default Claude account, whatever their utility session's grant says: they're the owner's, not a session's.

2026-10-29: fallback is built ([#252](https://github.com/bo0tzz/sloppod/issues/252)), as the ordered list on the grant (the option leaned towards above). The account in use is the first on the list that isn't at its usage limit, as its quota says. When a turn fails on the limit, the account last attached to its requests is kept as limited (until its known reset, or for 30 minutes; a reported limit with no reset also counts for 30 minutes), and if another on the list isn't, the session carries on at once with it, told which account hit its limit and which it carries on with. Only with every account limited does it wait, for the earliest reset among them. A limit that's over makes the first account the one in use again, so the list's order is the owner's preference, not a rotation. Falling back to another agent (Claude Code to Codex) isn't part of it: that loses the conversation.

2026-12-06: commit authorship is built ([#305](https://github.com/bo0tzz/sloppod/issues/305)). On a repository the session acts on with one of the owner's GitHub tokens, its commits name the token's user as author and committer, with no trailer; everywhere else they name the App's bot, as before. Both use the account's noreply address, `<id>+<login>@users.noreply.github.com`, which GitHub attributes by id. A checkout takes the identity of the repository it pushes to (its branch's `pushRemote`, else `remote.pushDefault`, else the branch's remote, else `origin`), so a fork the App pushes to keeps the bot even with a token-granted upstream. The identities are git config the supervisor writes (`.sloppod/git/identity.gitconfig`, included through `GIT_CONFIG_*`). It names the bot as `user`. Each such repository gets an `includeIf "hasconfig:remote.*.url:…"` section matching its `https://github.com/` URL in any case, with or without `.git`. Then each checkout gets an `includeIf "gitdir:…"` section naming its destination's identity, which the supervisor works out as the identities change and every 20 seconds, and which comes last, so it wins. Until then, e.g. just after a clone, any token-granted remote decides, which is wrong only for a checkout with more than one remote. Git can't condition config on one remote's URL, only on any remote's. The runtime sends them again when the session's grants change and when a link attaches to a running agent, so a token granted mid-session names the next commit. A sub-session's grant keeps its parent's token (above), and so the identity. A token whose user can't be read leaves its repository's commits to the bot's identity. The bot's own identity that can't be read is never made up: the supervisor keeps the identities it has, or refuses commits outside the tokens' repositories until it comes; an owner with no App has no default identity (ADR 17, 2026-12-10). A supervisor from before this takes one identity from the environment, the bot's, until its pod is recreated.

2026-12-08: an owner's own MCP server names its credential on the definition, not on each grant, and that credential can now be an `oauth` sign-in as well as a `token` ([ADR 21](0021-credentials-live-in-the-runtime.md), same date; [#579](https://github.com/bo0tzz/sloppod/issues/579)). A grant of a definition acts with the definition's credential, as it has since definitions came in ([ADR 2](0002-capabilities.md), 2026-10-29). One definition is one server with one sign-in. A grant naming another credential would need a second sign-in to the same server, and a token issued for one resource can't be used for another. Signing in again, or switching the definition to another credential, changes it for every session granted the server, from their next request. That's what renewing a lapsed sign-in needs.

An `oauth` credential acts as the owner at the server's service, as a person's token does. It still keeps the rules a `token` credential has, not the stricter ones above for person-held credentials:
- **The owner chose it.** A definition is in no starting set and is suggested for none. It's granted only by the owner, or by approving a session's `request_grant` that names it. The grant gives the server's tools as the owner signed in to them, and nothing beyond.
- **Nothing else changes with the identity.** The stricter rules exist because one `repo` grant does different things depending on whose identity it names: the App's reach or a person's, on the same repository, with proposals executed as either. A definition has only one identity. Granting the server is already choosing the identity.
- **A sub-session inherits it** as it inherits any definition: it can do nothing with it that its parent couldn't.
- **A standing approval** of `request_grant` names the capability, which is the definition, and so its one credential.

Every request with it is logged with the session and the server, as every request to `/servers/<name>` already is.

2026-12-10: a token's recorded reach is read again from GitHub, in place: the same credential, so the grants naming it keep working. Before, it was read once, when the token was added, so a repository given to the token on GitHub afterwards (a new one, say) wasn't offered and couldn't be granted with it; adding the token again made a second credential, while existing grants kept the old one. Now:

- Granting a repository with a token that doesn't reach it as recorded (from the grants list, a starting set, `request_owner_identity` or its approval) reads the token again first, and grants it if it reaches it now. A token read within the last minute isn't read again for a miss, so a session naming a repository the token doesn't reach can't have GitHub asked at every try. If GitHub can't be asked, or refuses the token, the recorded reach stands.
- Picking a token under "Act as", when adding a repository to a session or starting one, reads it again, so the picker offers what it reaches now.
- Settings has "Refresh repositories" on each token (`POST /credentials/{id}/refresh`).

The narrow-token rule for GraphQL still trusts the recorded reach: a token widened on GitHub since it was last read can count as narrow, and a GraphQL query can then follow it to a repository the session isn't granted with it, until something reads the token again. Reading on the authorizer's path would close that, but it's too slow there (Envoy waits 10 s for the authorizer, and a read is up to 11 requests). Instead every token is read again hourly, as one job across the runtime's replicas (`github_tokens`, ADR 38; a replica that lost the job keeps nothing it read), and the rule trusts a reach only if it was read within the last 90 minutes: an hour, with room for a run that comes late. A token GitHub refuses then, or one that can't be read, is logged and left as it was; once its reach is older than that, GraphQL with it reads as the App, as for a token that isn't narrow, until a read gets through. So the window is bounded by 90 minutes.

2026-12-13: the supervisor works out the checkouts' destinations at launch too, once the checkouts are in place and before the agent starts, so the window above, where any token-granted remote decides, is left only for checkouts made after the agent started. Before, the launch wrote the identities without destinations, and an existing fork with a token-granted upstream named the upstream's token user until the first look, even with no default.

2026-12-23: the new-session page's suggestion for a work item ([ADR 30](0030-work-items.md)) offers a repository that only one of the owner's tokens reaches, with that token, when the item's graph's autopilot settings ([ADR 32](0032-graph-autopilot.md)) grant the repository with it. An item in a graph about a repository the GitHub App isn't installed on (`bo0tzz/aur-operator`) got no repository when started by hand, though autopilot started its sessions there. The settings' `repo` grants that name a token, for the repositories the item is about, are the owner's choice of credential for that graph's work, so this keeps the rule of 2026-10-29: the suggester still never picks a credential, it carries one the owner picked. A repository the App reaches is still preferred when the item is about more than one, a grant naming a token the owner has since deleted is ignored, and a repository the draft names, or one no such grant covers, still comes through the App. There's no separate per-graph setting for it.
