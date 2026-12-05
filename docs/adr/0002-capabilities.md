# 2. Capabilities are composable, requestable grants

- Status: Accepted
- Date: 2026-10-26

## Context and Problem Statement

Today an agent session inherits everything its host user can do: every kubeconfig, SSH key, GitHub token and cloud credential. Permission rules and auto-mode classifiers only judge what the agent says it will do; they don't limit what it can do. A denied `kubectl` still leaves `curl` with the token from `~/.kube/config`.

We want each session to hold only what it needs, to be able to ask for more mid-session, and to give it up again.

## Decision Outcome

Access is modeled as **capabilities**. A capability is a declarative bundle that can contain:

- tools (a mise fragment, see [ADR 12](0012-tooling-via-mise.md))
- a credential provider (e.g. Kubernetes TokenRequest, a GitHub App installation token, an SSH certificate from the runtime's CA, an exec helper)
- a request policy, which decides individual requests to a service ([ADR 11](0011-enforcement-at-the-pod-boundary.md))
- network reach (egress rules)
- MCP servers
- an instruction snippet for the agent
- a grant policy: `ambient`, `auto`, `ask` or `never`, with a maximum TTL

Examples:

- `repo:<remote>:ro|rw`
- `kube:<cluster>:ro`
- `metrics:<cluster>`
- `exec@<host>`
- `namespace` (a per-session namespace for extra workloads)
- `resources` (CPU and memory for the session pod)
- `model:<provider>` (inference access for the session's agent)
- `web:read` (`GET`/`HEAD` to the open web with no credentials attached), plus narrower variants such as docs sites or package registries

**Default deny:** a session with no grants can reach nothing except its own channel to the runtime. Everything else is a capability, including model access and read-only web access.

A **grant** is a capability given to a session for a duration.

### Rules

- **Composition:** within a session, grants add up: tools, egress and credentials are combined.
- **Attenuation:** delegation only narrows. A sub-session or spawned worker *starts with* at most a subset of its parent's grants, so a parent can never hand out more than it holds. This follows AWS session policies, Devin's profiles and Paseo's sessions. Beyond that, a sub-session requests grants of its own like any other session.
- **Requests:** the agent can request a capability mid-session. A request carries:
  - a capability type
  - optionally one or more suggested targets
  - the access level (`ro`/`rw`)
  - a duration
  - a reason

  The human approves as-is, narrows it, swaps the target, or rejects it. When the agent suggests no target, the human picks one. The reason is recorded for audit but doesn't affect the decision. Requests have a pending TTL separate from the grant's maximum duration, and support delayed start. A session can never approve a request. This follows Teleport access requests and Sandstorm's Powerbox.
- **Only humans approve.** There is no session-facing surface for approving anything. Approvals come from a human, or from a standing approval or policy a human configured.
- **Standing approvals:** a human can pre-approve a request pattern (capability, target, which sessions, TTL) so matching requests are granted automatically.
- **Profiles** are named default sets of capabilities. A project can name one as its default ([ADR 1](0001-sessions-decoupled-from-directories.md)).
- **Starting set:** a new session gets a suggested starting set (project, capabilities, resources, model) from a cheap model reading the first message. The human confirms; anything under an `auto` policy just applies.
- **Revocation:** a grant can be revoked at any time. Revocation takes effect at the enforcement layer ([ADR 11](0011-enforcement-at-the-pod-boundary.md)), not by asking the agent.

### Consequences

- Good: sessions run with least privilege by default, and widening it is explicit, audited and time-limited.
- Good: the same model covers repositories, clusters, hosts, tools and pod resources.
- Bad: the runtime has to implement a policy engine and an approval UX. A badly designed request flow will just train the human to click "approve".

## More Information

MVP, 2026-10-27: the first request is the agent's `request_repository` tool: `repo` with `rw` on the session branch, one suggested target and a reason. It is carried as a `sloppod.repo.grant` proposal ([ADR 3](0003-proposals-and-trusted-executor.md)), so it shares the review queue and executor; the human approves or rejects it as-is. Durations, pending TTLs, narrowing and swapping the target aren't built. The user can also add a repository from the session directly. Either way the agent is told.

Prior art:

- [Teleport access requests](https://goteleport.com/docs/identity-governance/access-requests/access-request-configuration.md)
- [Vault leases](https://developer.hashicorp.com/vault/docs/concepts/lease)
- [AWS session policies](https://docs.aws.amazon.com/IAM/latest/UserGuide/access_policies.html#policies_session)
- [Sandstorm Powerbox](https://docs.sandstorm.io/en/latest/developing/powerbox/)
- [CB4A draft](https://www.ietf.org/archive/id/draft-hartman-credential-broker-4-agents-00.html)

2026-10-27: the `github` capability is read access to public GitHub. Each `repo` grant is what lets the session's GitHub credential reach a repository: reads at any access level, and pushes with `rw`. Tokens are minted for exactly those grants ([ADR 11](0011-enforcement-at-the-pod-boundary.md)).

2026-10-28: a `docs` capability ([#195](https://github.com/bo0tzz/sloppod/issues/195)), granted to new sessions by default: agents get Context7's hosted MCP server (`mcp.context7.com`) as `docs` tools, to look up current library documentation by library and topic. Its request policy lets through only the MCP endpoint, so no other part of the web opens up, and the exfiltration surface is that one service's query API. It's used without an API key, so it's rate limited; a key from a credential can come later. A session without the grant gets neither the server nor the egress.

2026-10-28: a standing approval belongs to one session: it covers that session's matching requests and proposals, and no others, so approving a pattern for one piece of work never widens what other sessions get. That's how they were built (`docs/api.md`, Standing approvals); "which sessions" above means that one session.

2026-10-28: grants can run out and the owner controls them while the session runs (#70, #112, for [ADR 28](0028-acting-as-the-owner.md)). A grant has an optional expiry; past it, or once revoked, it stops counting at once, since every reader of a session's grants (the authorizer on every request among them) leaves it out. The owner grants a capability the session lacks, extends or clears an expiry, narrows a grant (a repository it can push to becomes read only) or revokes it, through the session's grants list; the agent is told each change, and egress that depends on grants is applied again. Grant policies, pending TTLs and delayed starts are still to come.

2026-10-28: the starting set's first part (#232). A judgement suggests the title, the repository and which capabilities (from `github`, `packages`, `codex`) the first message needs; `docs`, read-only and reaching one service, comes with every session, and the user edits them before sending. A session starts with only what's sent, which can only narrow the defaults. Projects, resources and profiles are still to come.

2026-10-29: the bundle above is meant literally. A capability is a definition, data naming its parts, and the runtime assembles a session's reach from its grants' definitions without branching on names. What's built so far is a fixed set of names wired by hand (`repo`, `memory`, `docs`, `packages`, `model`, `codex`), so adding one means changing sloppod. Two decisions make the bundle real:
- **Owners define their own capabilities** in Settings and the API, as they do credentials. The plainest is an MCP server: a URL, the egress to reach it, and the credential to attach outside the pod ([ADR 29](0029-grants-name-their-credential.md)). Sloppod passes it through without knowing what it serves, e.g. the owner's VictoriaLogs and VictoriaMetrics servers, granted with `ask` to the sessions that need them. Request policies are built-in ones by name (`read-only`, `all`) or an extension's.
- **The built-ins become definitions shipped with the runtime,** keeping their names. What no definition can express comes from an extension the definition names ([ADR 7](0007-extension-points.md)): git push rules and proposals for `repo`, memini keys for `memory`, and scoped GitHub tokens for `github`.

Still to decide: per-owner or deployment-wide definitions, MCP servers through the authorizer or proxied by the runtime, and how params narrow a user-defined capability.

2026-10-29: the first owner-defined capabilities are built: MCP servers, per owner. Of the questions above, two are answered. The runtime proxies the server, at `/servers/<name>` on the sessions port, rather than the authorizer reaching it as egress. That way an in-cluster server needs no egress or certificate, and its credential (a new `token` kind) is attached outside the pod. Params don't narrow user definitions yet.

2026-10-29: `docs` is the first built-in on the definitions' path. A built-in names its MCP server's URL, if it's one, and the runtime serves it at `/servers/<name>` to the sessions granted it, as it does an owner's definition, with no credential; the agent's MCP config lists it like one. Its request policy is gone, and with it Context7's host as one the authorizer intercepts: the session reaches Context7 only through the runtime. Agents already running keep the old URL (`mcp.context7.com` directly) until they next start, so their `docs` tools fail until then, e.g. until a park and wake.

2026-10-29: what a definition's parts are. A definition is a list of parts, each of a kind that's an extension ([ADR 7](0007-extension-points.md)) and knows its own params:
- **`mcp {url}`:** an MCP server the runtime serves at `/servers/<name>`, with the definition's credential if it has one. Owners' definitions are made of these, for now.
- **`model {provider}`:** inference for the session's agent, with a credential of the provider's kind ([ADR 29](0029-grants-name-their-credential.md)). `model` and `codex` are this, for Anthropic and ChatGPT.
- **`github`:** GitHub through tokens scoped to the session's repository grants, with push rules and proposals. `github` is this. A repository is a param of it, with the credential it acts with.
- **`memory`:** a memini key minted at placement, the runtime's proxy, and the agent's plugin.
- **`egress {hosts}`:** hosts the pod reaches directly, uninspected. `packages` is this. Owners can't define it yet: it's the one part that opens the boundary rather than going through the runtime.

The core assembles a session's reach from its grants' parts without knowing which capability they came from. The behaviour behind each part, e.g. GitHub's request policy, stays code; what becomes data is which capability is made of which parts.


2026-10-29: a server an owner names can't be the runtime ([#349](https://github.com/bo0tzz/sloppod/issues/349)). Requests to it come from the runtime, so a definition whose URL pointed back at the runtime's API (`http://127.0.0.1:8080/api/v1`, or its Service) let the session use the user API, and its forwarded `X-Forwarded-User` header chose who it acted as: any user's sessions and proposals ([ADR 23](0023-users-and-ownership.md)), and approving its own proposals, which only humans do ([ADR 3](0003-proposals-and-trusted-executor.md)). Now the proxy never passes on headers that say who or where a request is from (`Forwarded`, `X-Real-IP`, `X-Forwarded-*`, the deployment's user header), for memini as well. A definition's URL can't name the runtime's pod or Service address, or a loopback, unspecified or link-local one; that's checked when it's made, and again for every connection, against the addresses its name resolves to then, so DNS can't move it there afterwards. Redirects go back to the agent rather than being followed. In-cluster servers elsewhere stay reachable.

2026-10-29: memory and the intercepted hosts follow a session's parts ([#69](https://github.com/bo0tzz/sloppod/issues/69)). The memini key, the agent's memory config and the memini proxy find a session's memory by the grant holding a `memory` part, not by the `memory` name. Each request policy is registered as the behaviour of one part (GitHub's of `github`, the model's of `model {Anthropic}`, Codex's of `model {ChatGpt}`), and a session's egress intercepts only the hosts of policies behind parts it holds; until then every session had every policy's hosts. A session without `github` can't look up or reach `github.com` or `api.github.com` at all, rather than reaching the authorizer and being refused there. That includes a session with a `repo` grant but no `github`: its repository was already refused to it (a repository is a param of `github`), so cloning it at start fails as before, now at the name lookup. memini isn't intercepted at all, since sessions reach it through the runtime.

2026-11-03: a grant made mid-session changes the agent's sloppod tools at once ([#323](https://github.com/bo0tzz/sloppod/issues/323)). The agent's MCP client lists sloppod's tools when it connects, so a `work` grant's tools appeared only after a park and wake. Now sloppod's MCP server says it notifies of tool list changes and keeps a stream open to the client (MCP's streamable HTTP `GET`), and when a grant change makes a session's tools differ from what its client last listed, it sends `notifications/tools/list_changed`; Claude Code lists them again. Codex has this only behind an under-development feature, left off. An owner-defined server granted mid-session still reaches the agent at its next start: ACP sets an agent's MCP servers when its session is created or loaded, and has no call to change them on a running one. Making those live would take either restarting the agent in place (the supervisor ends the agent process at a quiet moment and loads the session again with the new `mcpServers`, like replacing the pod for a new image but cheaper), or serving owner servers' tools through sloppod's own server, which would then be an MCP client of each and list their tools under its own, so the same notification covers them.

2026-12-04: reading other sessions' histories is a grant, `history` ([#506](https://github.com/bo0tzz/sloppod/issues/506)). A session's history holds whatever came up in it: what the user pasted, what was read in a private repository. So a session always reads its own (`sessions_search`, `sessions_read`), and reads the same owner's other live work sessions only with a `history` grant, covering only those whose repositories are all ones the reading session itself holds a repository grant of. It's a built-in with a `history` part, offered in a new session's starting set and on by default, and revocable like any grant; a sub-session gets it only when its parent names it in `spawn_session`'s `grants`, as with `subsessions` ([ADR 27](0027-sub-sessions.md)). Reviewers and the runtime's own model calls never have it. The decision is one function, checked on every call against the grants as they are then, plus every repository the target ever held a grant of (`session_repos`), since revoking a grant leaves what was read there in its history. Sessions from before this was tracked are closed to others until the owner verifies them.

2026-12-04: the starting set no longer suggests a title. A title judged from the first message alone named the task before the agent knew it, and the suggestion raced sending: one that came after sending had stopped waiting for it showed in the card but wasn't the title sent, and the first line sent in its place counted as one the user chose, which kept the agent's own name out. Now the agent names its session with sloppod's `name_session` tool once it knows what the session is about (offered only when nobody chose a title); until then the adapter's automatic title stands, or the first line. The judgement still suggests the repository and capabilities, which the session starts its first turn with, and sending still waits briefly for them.

2026-12-04: `codex` is offered in a starting set but off unless the user chooses it. It spends the owner's ChatGPT quota, and most sessions don't use it, so a session that should have it says so: neither matching nor a judgement suggests it, and a session created without a starting set doesn't get it. A session whose agent is Codex still gets it, as its model access. A suggestion lists what can be chosen (`offered`) next to what it suggests.

2026-12-04: an MCP server granted mid-session reaches the running agent ([#323](https://github.com/bo0tzz/sloppod/issues/323)), by the first of the two ways above: restarting the agent in place. ACP gives an agent its MCP servers only when its session is created or loaded; claude-agent-acp does take new `mcpServers` on a `session/resume` of a live session, but memini comes to Claude Code as a plugin rather than a server, and codex-acp's resume of a live thread wasn't shown to apply a new config, so the agent is restarted rather than resumed. The runtime remembers which of the grants' servers each agent's session started with (the supervisor keeps the list with the agent, so it survives a runtime restart); when a grant change makes them differ (granted, revoked or run out), it waits until the session is quiet — no turn, nothing queued, no open request, none of the agent's commands running, by a report on them from after its last turn ended — and asks the supervisor to restart the agent ([ADR 17](0017-in-pod-supervisor.md)). What arrives meanwhile, the grant's own notice included, waits for the new agent, which loads the session and carries on with its conversation. A busy agent is restarted once its turn ends, or by a minute's sweep. The same restart covers a server that was down when the agent started: an MCP client that can't connect at the start runs without the server from then on (memini after the 2026-11-26 node drain, for six days). The supervisor now waits up to two minutes for the grants' servers and memory to answer before starting the agent, and when it started without some, it keeps trying them and tells the runtime when they answer, which restarts the agent in the same way. The agent's notice for a granted server says this instead of asking for a park and wake.

2026-12-05: MCP servers that an operator runs, or that its catalog lists, are offered to add as definitions ([#405](https://github.com/bo0tzz/sloppod/issues/405)). Adding a server means typing its URL in Settings, while the servers themselves are increasingly declared in the cluster: of the 305 GitOps repositories kubesearch indexed in November 2026, 20 deploy the ToolHive operator, against a handful for agentgateway, kagent or kmcp and none for the MCP lifecycle operator. So:
- **A definition source is an extension** ([ADR 7](0007-extension-points.md)) that offers MCP servers: a name, a description, a URL and the headers it needs, each with where it came from. The core lists what every source offers and never knows which source it has. Operators' APIs are young and change (ToolHive moved to `v1beta1`, the lifecycle operator is heading for `v1`), so each lives behind it.
- **ToolHive is the first source.** The runtime watches `MCPServer`, `MCPRemoteProxy`, `VirtualMCPServer` and `MCPServerEntry` (`toolhive.stacklok.dev/v1beta1`) in the namespaces the chart lists, the way it watches the LiteLLM operator's resources: a missing operator is said once and looked for again every 10 minutes. The first three run a proxy and give its in-cluster URL in `status.url`; an `MCPServerEntry` is a remote server nobody here runs (`spec.remoteUrl`, e.g. `https://beta.kubesearch.dev/mcp`), which is how servers the owner doesn't host get in. A server is offered while its phase is `Ready`, or for an entry, which has no proxy, `Valid`: ToolHive has checked its declaration (its group, auth config and header Secrets exist), not that the remote server is up.
- **Offered, never granted.** Every user is offered every server the sources find, as with the LiteLLM operator's models: the chart's namespaces decide what's on offer, and offering grants nothing. An owner adds one as their own definition in one step, editing its name and description, and picking a credential where it needs one. An entry's headers come from Secrets in ToolHive's namespace, which the runtime doesn't read; the owner gives the same value as a `token` credential naming that header. Then it's granted per session like any definition.
- **A definition follows its source.** It records the object it came from and is served at that object's current URL, so a proxy that moves keeps working. While the object isn't `Ready` (an entry `Valid`) or is gone, the definition shows as unavailable and its grants reach nothing; its URL can't be edited, since it isn't the owner's. The #349 checks apply to the URL each time, as to a typed one.
- **The runtime's own identity to ToolHive comes later.** ToolHive takes requests from whoever reaches it unless the server names an `oidcConfigRef`. Session pods can't reach it (only the runtime can), and sloppod's grants decide which session gets which server, so the first cut sends no identity, or the owner's `token` credential. ToolHive can also check Kubernetes service account tokens; the runtime presenting a projected token, with an audience per server, is a later step.
- **The second source is the MCP Registry API** (`/v0.1/servers`, frozen in October 2025), the standard catalog the official registry, Anthropic's, ToolHive's registry server and curated lists all serve. Its `server.json` gives each hosted server's `remotes` with the headers they need, marked secret or not, so Settings can search a catalog for a hosted server and add it. It doesn't stand in for the cluster source: in-cluster servers appear there only through ToolHive's registry server, which almost nobody runs, and a listing doesn't say whether a server is up.
- **Servers that only take OAuth are reached with sloppod as the OAuth client,** not through a proxy in front of each. Most hosted servers (GitHub's, Cloudflare's, Linear, Sentry) take only OAuth, and until now sloppod could attach only static tokens. MCP's 2026-07-28 authorization revision deprecates dynamic client registration for Client ID Metadata Documents: the runtime publishes one document at its own URL and uses that URL as its client id with any authorization server, with nothing registered per server. The owner signs in to a server from Settings once; the runtime keeps the refresh token as a credential of a new kind ([ADR 21](0021-credentials-live-in-the-runtime.md)) and attaches access tokens on the way, so no token enters the pod. Its design is its own piece of work.

Considered: pointing one definition at a gateway that aggregates every server (a ToolHive `VirtualMCPServer`, agentgateway, Obot, ContextForge). It needs no discovery, but makes every server one grant, where sloppod grants each per session; a gateway stays something a definition can name. The MCP lifecycle operator was the first source #405 named; nobody indexed runs it, and it can come later behind the same extension. MCP server cards (SEP-2127) describe a server whose address is already known, so they don't find servers.

2026-12-05: the later step above presents the session's identity to ToolHive, not the runtime's ([#196](https://github.com/bo0tzz/sloppod/issues/196)). When forwarding a request to a server with an `oidcConfigRef`, the runtime requests a short-lived token (TokenRequest) for the session's ServiceAccount, bound to the session's pod, with that server's audience, so ToolHive sees which session is calling. The pod doesn't present a token itself: it reaches MCP servers only through the runtime, which enforces the grants. Its own token (audience `sloppod`) mustn't leave either, because ToolHive's plain OIDC forwards the incoming token to the MCP server. For the same reason the runtime never mints an audience the Kubernetes API accepts: it expects a fixed audience per object and shows a definition whose `oidcConfigRef.audience` differs as misconfigured. Until a ToolHive server holds a credential, a network policy letting only the runtime reach the proxies is enough, so this waits until then.

2026-12-05: a starting set's suggestion only adds. It used to be a judgement that could leave out GitHub or packages, and it did so for sessions that needed them: one couldn't clone the repository it was asked about, another had to stop and ask for push access. A missing grant costs a stalled session; an extra one costs little, since every outward action is a proposal anyway. Now no model is asked: a suggestion is every built-in on by default plus a repository the first message (or the work item it's for) names, and the card says why it added it. What should be off for most sessions is off by default (`codex`), not left to a guess. The "Starting set" bullet above (a cheap model reading the first message) no longer holds.

2026-12-05: an offered server that needs no credential is granted straight from the offer. Adding one first was a step with nothing to decide for most servers: no credential to pick, and the object's name kept as the definition's. Since the grant is what gives a session anything, the add step guarded nothing. So a session's Grants and the new-session card list the available servers that take no headers beside the owner's own capabilities, and granting one (`params: {offered}`) adds it as the owner's definition then, under the object's name and described by its object. Offering still grants nothing: a server reaches no session until its owner grants it, and every user gets a definition of their own, which they can describe differently or delete afterwards. A server that takes a credential is still added in Settings first. Not done: adding every offered server to every user as it appears. That would put a new server in the namespace into everyone's capabilities without anyone choosing it.
