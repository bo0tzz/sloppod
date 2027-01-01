# 7. Extension points have plugin-shaped boundaries

- Status: Accepted
- Date: 2026-10-26

## Context and Problem Statement

Much of sloppod is meant to vary:

- which agents it runs
- which services sessions can reach, and how requests to them are authorized
- which outward actions exist
- what can wake a session
- where sessions are placed
- where memory lives

We'll start with built-in implementations, but should be able to extract them into real plugins later without rewriting the core.

## Decision Outcome

Every extension point is a narrow, versioned contract, and the core only talks to implementations through it.

- **Contracts:** inputs and outputs are plain, serializable data. No shared mutable state, and no reaching into core internals.
- **No special-casing:** built-in implementations register through the same interface an external plugin would use. The core never branches on which implementation it is dealing with.
- **Declarative manifests:** each implementation describes itself with a manifest (name, version, what it contributes, configuration schema), which the runtime stores like any other config ([ADR 6](0006-self-reference.md)).
- **In-process for now:** in Rust ([ADR 14](0014-rust.md)), contracts are traits whose arguments and results are serde types, shaped so the implementation can later move behind a process boundary (gRPC or JSON-RPC, in the style of MCP and ACP) without changing callers.
- **Plugins bundle contributions.** A plugin can contribute to several extension points. For example, a GitHub plugin would provide:
  - a credential provider (GitHub App installation tokens)
  - a request policy (REST, GraphQL and git smart HTTP)
  - proposal kinds (`github.pr.create`, `github.comment`)
  - a wake source (webhooks)

Extension points so far:

| Extension point | Contract |
|---|---|
| Agent adapter | Starts an agent in a session pod and speaks ACP ([ADR 9](0009-acp.md)) |
| Credential provider | Mints a credential for a grant, with expiry |
| Forge | Reads repositories where they live, GitHub first, as one of a user's identities there ([ADR 40](0040-forges.md)) |
| Request policy | Decides one request for a service and says which credential to attach ([ADR 11](0011-enforcement-at-the-pod-boundary.md)) |
| Capability part | One kind of part that capability definitions are made of (`mcp`, `model`, `github`, `memory`, `egress`, `work`), with its own params and behaviour ([ADR 2](0002-capabilities.md)) |
| Proposal kind | Schema, renderer, executor ([ADR 3](0003-proposals-and-trusted-executor.md)) |
| Enforcer | Applies a session's egress and redirection to the data plane, e.g. Cilium |
| Wake source | Emits events that can satisfy wake conditions ([ADR 5](0005-park-and-wake.md)) |
| Placement backend | Creates, suspends and deletes session pods ([ADR 16](0016-agent-sandbox.md)) |
| Memory provider | Memory storage and recall ([ADR 8](0008-shared-memory-service.md)) |
| Model provider | Offers models of Anthropic-compatible endpoints, and gives a session on one its grant, key and endpoint (#461) |
| Definition source | Offers MCP servers that owners add as definitions: from an operator's resources (ToolHive first) or a catalog (the MCP Registry API) ([ADR 2](0002-capabilities.md), #405) |
| Sealer | Seals a secret the user enters to keys from a source the agent can't write, in the browser where it can, verifies the result and says how it's delivered ([ADR 36](0036-secrets-sealed-outside-the-pod.md)) |
| Blob store | Keeps large bytes the runtime can lose out of Postgres, by key: put, get, delete and list by prefix, a missing blob reading as none ([ADR 34](0034-reaching-what-a-session-serves.md)) |

### Consequences

- Good: extracting plugins later is mostly packaging, and third parties can extend sloppod without forking it.
- Bad: we design interfaces before we've learned their shape. Versioned contracts will need care when we change them.

## More Information

2026-10-27: the `CredentialProvider` trait was removed from `sloppod-contracts` because nothing implemented it. GitHub installation tokens are minted by the GitHub client, which the GitHub request policy calls when it decides to attach a credential. Credential provider stays an extension point in the design; its contract comes back when there's a second provider to shape it against.

2026-11-07: a model provider extension point, `ModelProvider` in `sloppod-contracts` ([#461](https://github.com/bo0tzz/sloppod/issues/461)). Sessions can run on models of Anthropic-compatible endpoints, which come from two places: the owner's own endpoint credentials, and the proxies the LiteLLM operator runs, discovered from its `LiteLLMProxy` and `LiteLLMModel` resources. Each provider offers its models (named `endpoint:<location>:<model>`, the location being the endpoint in the provider's terms, which it alone owns), turns one into the session's `endpoint` grant, makes ready what a session needs (the operator's provider makes a `LiteLLMVirtualKey` for it), says where its requests go and with which key, and removes what it made when the session no longer needs it. The core dispatches by location and never knows which provider it has; both built-ins register through it.

2026-12-04: the table's "capability type" is now "capability part" ([#74](https://github.com/bo0tzz/sloppod/issues/74)). Since ADR 2's notes of 2026-10-29, a capability is a definition, data naming its parts, so what varies by code is the kind of part, not the capability. Part kinds are a `Part` enum in the runtime, not a contract yet. Of the table, `sloppod-contracts` has traits for the agent adapter, request policy, proposal kind, enforcer, placement backend and model provider; credential provider, wake source, memory provider and capability part have none yet.

2026-12-07: a sealer extension point ([ADR 36](0036-secrets-sealed-outside-the-pod.md), [#375](https://github.com/bo0tzz/sloppod/issues/375)). It's the first with a half that runs in the browser: the runtime's `Sealer` trait finds the keys, checks the template and verifies the result, and a UI module registered under the same name seals the values, so for a sealer that seals in the browser their plaintext never reaches the runtime. A plugin that adds a sealer brings its browser half too. Not built yet.

2026-12-08: a blob store extension point, `BlobStore` in `sloppod_contracts::blob` ([ADR 34](0034-reaching-what-a-session-serves.md)). Its first use is the copies of files sessions show, `shown/<session>/<shown id>`; keys are `/`-separated segments of letters, digits, `.`, `_` and `-`, so they mean the same in any store. S3 is its one implementation (`object_store`, in the runtime), and a bucket is required: the runtime checks it can write there as it starts.

2026-12-27: a forge extension point, `Forge` in `sloppod_contracts::forge` ([ADR 40](0040-forges.md)), for repositories that aren't on GitHub. It has the reads the board and proposals share, with GitHub as its one implementation until Forgejo's, whose API it was checked against.
