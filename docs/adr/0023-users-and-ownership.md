# 23. Users and ownership

- Status: Accepted
- Date: 2026-10-27

## Context and Problem Statement

sloppod has one user today. Retrofitting users later means touching every table and every request path, while building multi-user features now (sharing, teams, roles) is work nobody needs yet.

## Decision Outcome

Build the seams, not the features.

- **Every request has a user.** The authenticating proxy in front of sloppod passes the user's name in a header (default `X-Forwarded-User`); without it, requests act as a configured default user or are refused.
- **Everything has an owner:** sessions and credentials have one, and proposal decisions record who decided.
- **Credentials resolve per owner** ([ADR 21](0021-credentials-live-in-the-runtime.md)): a session uses its owner's Claude account, GitHub App and memory home.
- **One rule for now:** users see and act on their own sessions, proposals and credentials only. On `/acp`, a connection may only act on sessions it loaded, and loading checks ownership.

Sharing, teams, roles, delegated approval and quotas build on these seams later.

### Consequences

- Good: multiple users need no schema or request-path rework later.
- Bad: identity is only as good as the proxy; anything that reaches the runtime directly can claim any user, which the deploy docs call out. (Superseded 2026-10-29, below: the runtime validates the proxy's signed token itself.)

## More Information

2026-10-29: the runtime checks who a request is from itself, rather than believing a header ([#40](https://github.com/bo0tzz/sloppod/issues/40)). Until now, every request to the user API acted as whoever `X-Forwarded-User` named, and only the network policy decided who could send one. That held while the gateway was the only way in, and stopped holding once the runtime made requests of its own: its `/servers` proxy, forwarding a session's request to an MCP server an owner defined, could be pointed at the runtime's API over loopback, which no network policy sees, and act as any user ([#349](https://github.com/bo0tzz/sloppod/issues/349)). Closing that path fixes the instance; the cause is that a header anyone on the path can write is the whole of the identity.

So:

- **The gateway's signed token is the identity.** The authenticating proxy already validates the user's OIDC login (Envoy Gateway's `SecurityPolicy`); it forwards the ID token, and the runtime validates it again, against the identity provider's published keys (JWKS, cached and refreshed on an unknown key id), checking its signature, issuer, audience and expiry. The user is a configured claim (`preferred_username` by default). A request without a valid token is refused with `401`; a bare `X-Forwarded-User` counts for nothing.
- **Configured in the chart:** the issuer URL, the audience, the claim, and the header the token comes in (`Authorization: Bearer`, or the cookie or header the gateway uses). Without an issuer the runtime keeps today's behaviour, the header or `auth.defaultUser`, for local clusters (`dev/`), and logs at startup that requests aren't authenticated.
- **`/acp` too:** its WebSocket upgrade is checked the same way, and the connection keeps the user it was opened as. A token that expires during a long-lived connection doesn't end it; the next connection needs a fresh one.
- **Session pods are still refused** as users, as defence in depth, and the `/servers` proxy still never forwards identity headers or reaches the runtime itself (#349).

Considered: a shared secret between gateway and runtime (simpler, but one more secret, and a leak of it is as bad as no check at all); mTLS from the gateway (strong, but ties the runtime to how the gateway is deployed, and still trusts a header for which user). Validating the token the identity provider signed needs no secret of the runtime's own and keeps "who" in the same signature that proves it.

2026-11-03: each user keeps their own instructions for their sessions ([#342](https://github.com/bo0tzz/sloppod/issues/342)). The chart's `instructions` value was the only place for them, one string for every user of a deployment, from before there were users. Now `instructions` is a user setting next to `model`, `review` and `timezone`, edited on the Settings page. Work sessions and their sub-sessions get their owner's, after the chart's value while it still exists (#343 removes it), where the chart's went: Claude Code's user-level `CLAUDE.md`, and ahead of the session prompt in Codex's `AGENTS.md`. Review sessions keep the reviewer's own. A change reaches a running session at its agent's next start.

2026-12-04: the chart's `instructions` value is gone ([#343](https://github.com/bo0tzz/sloppod/issues/343)), with the ConfigMap that carried it and `SLOPPOD_INSTRUCTIONS_FILE`. A work session's instructions are its owner's alone.

2026-12-06: each user also keeps skills for their sessions ([#403](https://github.com/bo0tzz/sloppod/issues/403)), like their instructions: owner-wide, so every one of their work sessions (sub-sessions included) gets them, and review and utility sessions don't. A skill is in the open Agent Skills format, validated by the spec's rules, and is written in Settings or fetched from a directory of a GitHub repository at a pinned commit, which changes only when the owner takes another after seeing the diff, since its scripts run in their pods. The runtime holds the files, and the supervisor writes them where the session's agent loads skills natively (Claude Code's skills directory, Codex's `~/.agents/skills`) at every start, so a change reaches a running session at its agent's next start; an agent that can't take one goes without it, and Settings says so. Per-session skills are left for later, most naturally as something a tag brings (ADR 31). See `docs/api.md`, "Skills".

2026-12-06: a session can propose a skill for its owner (`propose_skill`, a proposal under ADR 3): one it wrote, or a directory of a repository pinned to a commit when it's proposed. It's validated when proposed, the owner reviews its files (or, for one named like a skill they have, what it changes there), and approving saves it as theirs, as Settings would. No standing approval covers it, since its scripts run in all of the owner's pods. See `docs/api.md`, "Proposals".

2026-12-07: how the check of 2026-10-29 is built, what it does when something fails, and how a deployment moves to it ([#40](https://github.com/bo0tzz/sloppod/issues/40)). Nothing of 2026-10-29 has been built yet: the runtime still believes `X-Forwarded-User`. This amendment is agreed before it is, and where it differs from 2026-10-29, it wins.

- **The token is the ID token, and the gateway forwards it.** Envoy Gateway's OIDC `SecurityPolicy` already holds it after login. `oidc.forwardIDToken` with the `Authorization` header sends it as `Bearer`; on a gateway without that field, the runtime reads it from the `IdToken-<suffix>` cookie instead (`oidc.cookieNames.suffix` pins the name). The ID token, not the access token: an ID token is always a JWT whose audience is the client, while an access token may be opaque or meant for another API. `docs/deploy.md` drops the `jwt.claimToHeaders` mapping and shows `forwardIDToken` and `refreshToken: true`.
- **What the runtime checks.** The signature, against the issuer's keys (found from `{issuer}/.well-known/openid-configuration`, or `auth.oidc.jwksUrl` to skip discovery), with asymmetric algorithms only (no `none` and no `HS*`, which would make the public key a shared secret); `iss` equal to the issuer; `aud` containing the audience (the gateway's client id); `exp` and `nbf` with 60 seconds of leeway for clock skew. The user is the configured claim (`auth.oidc.userClaim`, `preferred_username` by default); a token without it, or with it empty, is refused like a bad one. Nothing else in the token counts: no groups or roles yet.
- **The chart's values** are `auth.oidc.issuer`, `audience`, `userClaim`, `jwksUrl`, and where the token comes from (`tokenHeader`, `Authorization` by default, or `tokenCookie`). The chart's network policy lets the runtime reach the issuer. An issuer set without an audience fails at startup.
- **The header counts for nothing once an issuer is set.** `auth.userHeader` is ignored then, and the runtime says so at startup if it's set to anything but its default. Requests the runtime forwards for sessions (endpoints, `/servers`, memory, telemetry) drop the token header and cookie as they drop the user header today.
- **`auth.defaultUser` is for dev clusters only.** Set together with an issuer, the runtime refuses to start, rather than pick one. Without an issuer, requests act as `auth.defaultUser`, and the runtime logs at startup that they aren't authenticated. Without either, every request to the user API is refused. That's what `dev/` and `dev/e2e.sh` run on, unchanged. The header without an issuer, which 2026-10-29 kept, lasts for one release, while deployments move over (below); then it goes.
- **`/acp`** is checked at its WebSocket upgrade, as 2026-10-29 says. The connection keeps its user until it closes. A token that expires while it's open doesn't end it; the next connection needs a fresh one.
- **Session pods** are still refused as users, however the runtime recognises them (by IP today; by the pod's own identity once that's built), before the token is looked at. Their own port and the supervisor link don't change: a token plays no part there.
- **`sloppodctl`** sends a token from `SLOPPOD_TOKEN` as `Bearer`, for a deployment with an issuer; against a dev cluster it needs none.

Failure modes:

- **A missing, malformed, badly signed or wrong-audience token** is `401` with a reason that names the check that failed ("audience mismatch", "expired"), never the token. The runtime logs each refusal at `info` with that reason, and the value it expected (the issuer, the audience, the claim's name), so a misconfiguration shows in the log at the first request.
- **An expired token**, the common case: the gateway renews the ID token with its refresh token (`refreshToken: true`) before it lapses, so the UI rarely sees one. When it does, a `401` from the API makes the UI reload the page once: the gateway sees the expired cookie and sends the browser through login. A second `401` straight after shows an error, not a loop.
- **Key rotation:** keys are cached. A token signed with a key id not in the cache fetches the key set again, at most once every 30 seconds, so tokens with made-up key ids can't make the runtime hammer the provider. The set is also fetched again every hour, dropping removed keys.
- **The provider down:** the cached keys keep working, however old, since a key that was valid stays valid until the provider publishes a set without it. A token whose key the runtime can't fetch is `503` ("can't reach the identity provider"), not `401`, so the UI shows an outage, not a login. If the runtime starts while the provider is down, it starts anyway and retries with backoff: sessions, their supervisor link and the authorizer don't depend on it, and only the user API answers `503` until the keys arrive. Readiness doesn't wait for the keys, which would take the runtime out of service for sessions too.
- **Getting back in after a mistake.** All of this lives in the chart's values, not in the database or Settings, so nothing done in the UI can lock the owner out, and a wrong value is fixed with `helm upgrade`. If the gateway itself is broken, the way in is the cluster, in this order: first take away every other way to port 8080 (delete the `HTTPRoute` to the runtime, or whatever else routes to it), since what follows makes every request that reaches it the owner, whoever sends it. Then set `auth.oidc.issuer` to empty and `auth.defaultUser` to the owner's name, `helm upgrade`, and use the UI through `kubectl port-forward svc/sloppod`. When the repair is done, set the issuer again and clear `auth.defaultUser` before the route goes back. The startup log says that requests aren't authenticated while it lasts.
- **A different name is a different user.** Ownership is by the name the claim gives. If it differs from what `X-Forwarded-User` carried (another claim, or a provider that formats it differently), the owner signs in as a new, empty user, and their sessions and credentials seem gone. Nothing is lost: setting `userClaim` right brings them back. To make this visible, the runtime logs, once per name, a request from a user it has no rows for.

Rollout, for a deployment behind the gateway today:

1. Upgrade to the release with the check. With no issuer set, nothing changes yet, apart from a startup warning that the header is about to stop counting.
2. Change the `SecurityPolicy` to forward the ID token (`docs/deploy.md`), keeping `claimToHeaders` for now. Requests now carry both.
3. Set `auth.oidc.issuer` and `audience` (and `userClaim`, if the header came from another claim) and `helm upgrade`. Load the UI: if it shows the owner's sessions, the names match. If it shows none, the claim gives another name (above); if it's `401`, the log says which check failed.
4. Remove `claimToHeaders` from the `SecurityPolicy`.

The release after drops the header without an issuer; a deployment that hasn't set an issuer by then refuses requests, and logs why, until it does.
