# 40. Repositories can be on any forge, and their names say which

- Status: Accepted
- Date: 2026-12-27

## Context and Problem Statement

sloppod only knows GitHub. A repository is `owner/name` everywhere: in grants, on the board, in proposals, in work items' links and in about ten tables. Everything that reads or changes one calls the GitHub client. A user whose repositories are on a Forgejo can let sessions reach its host (`host`, [ADR 2](0002-capabilities.md)), but then the traffic goes straight there: sloppod attaches no credential, guards no push, and can't propose a pull request.

Forgejo looks like GitHub and isn't. Read from its API description and source on 2026-12-27, for 15 (the LTS) and 17:

| | GitHub | Forgejo |
|---|---|---|
| Runtime's identity | An App, minting tokens for an hour and for chosen repositories | An access token somebody makes; minting one takes the account's password |
| Narrowing a token | When it's minted | When it's made, to chosen repositories since 15; public repositories stay readable |
| GraphQL | Yes; pull requests' checks and reviews are read with it | None |
| Comparing commits | Status, ahead and behind counts, merge base | Commits, their count and the files changed |
| Merging branches without a pull request | `POST /merges` | None |
| Auto-merge | Turned on for an expected head commit | Scheduled for the pull request; the head commit given with it isn't kept, so what merges is whatever the head is by then |
| Push options | None documented that change settings | `repo.private` and `repo.template` change the repository's settings |
| Pull requests from a push | No | A push to `refs/for/<branch>` opens one |
| Draft | A field | A prefix of the title |
| Re-running CI, and its logs | Yes | Since a version after 15 |
| Stacks | Yes | None |

## Considered Options

- Point the GitHub client at a Forgejo
- Give sessions git on a Forgejo and nothing else
- A forge contract, with GitHub and Forgejo behind it

## Decision Outcome

Chosen option: **a forge contract**. The GitHub client can't be pointed at a Forgejo: half of the table above would fail, some of it silently. Git alone would leave out proposals, which are what makes a session's work reviewable ([ADR 3](0003-proposals-and-trusted-executor.md)).

- **A name says which forge.** `owner/name` is on GitHub. A repository on any other forge starts with its host, `git.example.com/owner/name`. Nothing stored changes meaning, so nothing is migrated, and equal names on two forges can't be mistaken for each other. Each repository has one name but for its case: GitHub's own host, a port and `.git` are refused, so no second spelling gets past a comparison with a grant. `forge::RepoName` in `sloppod-contracts` is the only place a name is taken apart or a link is made from one; the UI's half is `ui/src/lib/forge.ts`.
- **`Forge` is the contract** ([ADR 7](0007-extension-points.md)). It starts with the reads that the board and proposals share, and gains what each step below needs when it needs it, checked against both forges, rather than all of GitHub's client at once. What a forge can't do (stacks, on Forgejo) is refused with the reason when it's proposed, not when it's approved.
- **A host sloppod isn't connected to is an error,** never looked for on GitHub.
- **A Forgejo is one of a user's credentials:** its address and an access token. The user says whose account the token is of when they add it:
  - **A bot's** is a service's identity, like the App: it's a default for new grants, and sub-sessions inherit it.
  - **A person's** follows [ADR 29](0029-grants-name-their-credential.md)'s rules for those: always asked for, never suggested, inherited only for the child's own branches.
- **The authorizer is the boundary.** With no token per session, the token reaches more than the session's grants. So a request gets it only when it names one repository the session is granted, as with a `github-user` token today, and anything whose repository can't be told goes without.
- **Pushes are guarded as on GitHub,** to `refs/heads/` branches the session may push, which leaves out `refs/for/`. A push that carries options is refused.
- **Auto-merge** is cancelled before a push to its branch is let through, not after, since Forgejo wouldn't hold the merge to the reviewed commit.
- **Its host becomes the policy's.** Once a Forgejo is connected, sessions reach it through the authorizer and no longer directly, even where the user lets all their sessions reach the host.

### Consequences

- Good: GitHub works as before, and a third forge is an implementation, not another survey of the code.
- Good: a Forgejo's repositories get the board, reviewed proposals and guarded pushes.
- Bad: for a Forgejo the runtime's own checks are the only thing between a session and what the token reaches. A token of a bot's, made for chosen repositories, keeps that small.
- Bad: links assume that a host is a Forgejo, since a name doesn't say which software is there. A third kind of forge has to change that.
- Bad: what sessions did on the host directly, such as publishing packages, stops when it's connected, unless the policy allows it.

## More Information

It's built in steps, each a pull request:

1. This record, names and links, and the contract with GitHub behind it. No name with a host is accepted yet.
2. The Forgejo credential and request policy: cloning, reading and guarded pushes.
3. Pull requests, issues and merging.
4. Webhooks, checks and re-runs, and the rest of the UI.

To settle on the way:

- **A Forgejo in sloppod's own cluster.** Cilium's rules for a host don't select its own endpoints ([ADR 11](0011-enforcement-at-the-pod-boundary.md), 2026-12-13), so one behind a Service or load balancer of the same cluster may need a rule of another kind.
- **Whose host it is.** Request policies' hosts are the deployment's, and credentials are a user's. One user connecting a Forgejo shouldn't take the host from the others' sessions.
