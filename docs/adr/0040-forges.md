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
- **Its host is the policy's for sessions that have a repository there.** Such a session reaches the host through the authorizer and not directly, even where the user lets all their sessions reach it. For any other session, connecting a Forgejo changes nothing.

### Consequences

- Good: GitHub works as before, and a third forge is an implementation, not another survey of the code.
- Good: a Forgejo's repositories get the board, reviewed proposals and guarded pushes.
- Bad: for a Forgejo the runtime's own checks are the only thing between a session and what the token reaches. A token of a bot's, made for chosen repositories, keeps that small.
- Bad: links assume that a host is a Forgejo, since a name doesn't say which software is there. A third kind of forge has to change that.
- Bad: what a session did on the host directly, such as publishing packages, stops once it's granted a repository there, unless the policy allows it.

## More Information

It's built in steps, each a pull request:

1. This record, names and links, and the contract with GitHub behind it. No name with a host is accepted yet.
2. The Forgejo credential and request policy: cloning, reading and guarded pushes.
3. Pull requests, issues and merging.
4. Webhooks, checks and re-runs, and the rest of the UI.

To settle on the way:

- **A Forgejo in sloppod's own cluster.** Cilium's rules for a host don't select its own endpoints ([ADR 11](0011-enforcement-at-the-pod-boundary.md), 2026-12-13), so one behind a Service or load balancer of the same cluster may need a rule of another kind.

2026-12-28: whose host it is, settled: a session's own. The first version of this record had a connected host become the policy's for every session. Request policies' hosts were the deployment's, so one user connecting a Forgejo would have taken the host from everyone else's sessions, and from their own that only read it. A policy can now also name hosts from a session's grants, and Forgejo's names those of its `repo` grants.

2026-12-28: what a session's reads get the token for is a list of the API's routes under a granted repository, not every `GET`. One of those hands out a CI runner's registration token, and others show webhooks' settings. Requests that ask to act as another account (`sudo`, by which a site administrator's token does) or bring a token in the query are refused.

2026-12-28: a token made for chosen repositories can't say whose it is or what it reaches, since Forgejo gives such tokens only the repository and issue scopes. The user then says both when adding it, and each repository is checked with the token.

2026-12-28: what the request policy decides beyond the list of routes:

- **Bodies.** A `GET` with a body is refused, as is a re-run of CI with one: Forgejo reads a form's fields from the body as it reads the query, `sudo` among them.
- **Answers about other repositories.** A comparison with a fork (`main...someone:branch`), a repository's forks, and an issue's timeline, dependencies and blocks are refused, since they answer with what the token reads elsewhere.
- **Pushes.** Every branch's scheduled merge is cancelled before the push is let through, and a push that called one off is refused once, saying so. Nothing turns the merge back on after a rebase, as on GitHub (#106), since Forgejo wouldn't hold it to the commit that was compared. The push is logged before the cancelling, so whoever schedules a merge has to look for a push in the log after scheduling it, and cancel it if there is one.
- **LFS** is as on GitHub: its transfers are refused.
- **Egress** is applied again when a session is granted a repository on a Forgejo, which brings its host with it.

2026-12-28: pull requests, issues and merging (step 3). Proposals act on a Forgejo with the token the session's grant names, through the same kinds as on GitHub; what differs:

- **Setting a pull request to merge** schedules its merge for when its checks pass, at the commit that was reviewed, and only from the session's own branches, which only sloppod's push guard pushes to. From any other branch, such as a bot's, a push sloppod doesn't see would be merged unreviewed, so `propose_merge` refuses it there and it's merged by hand. One onto another branch than the default isn't set to merge, even when that was asked for. Scheduling is held back by pushes as GitHub's auto-merge is (`hold_merge`, shared): a push let through lately keeps it off, and the push log is read again once it's scheduled, so a push the guard let through while it was being scheduled, which the guard's cancelling missed, cancels it.
- **Stacks** are refused when they're proposed, with what to do instead.
- **A base that merged** isn't followed: there's no merging of branches without a pull request in the API to leave out what merged with it, so a proposal whose base is gone is held for its author to propose again.
- **Following a pull request** reads its state, mergeability, commit statuses, reviews and comments, and observes them as it does GitHub's answer. A Forgejo says neither when a pull request was last active nor how it stands to merge, so it's never told stuck.
- **Work items' links** take `host/owner/name#number`, and are followed with the first of the owner's bots' tokens on that host that reaches the repository. A person's token is never used for them, since links are the owner's and not a session's, and a person's token is used only where the user chose it ([ADR 29](0029-grants-name-their-credential.md)). With no bot's token reaching it, a link isn't followed, and says why on the item (`unfollowed`) until one does.

2026-12-28: webhooks, waits and skills (step 4).

- **A Forgejo's webhook secret is kept on its credential,** sealed beside the token, as a GitHub App's is on the App's: a Forgejo is one of a user's credentials, and so is the trust in what its webhooks say. Its deliveries come to a path of their own, `/webhooks/forgejo`, signed as Forgejo signs them (`X-Forgejo-Signature`, the HMAC-SHA256's hex alone), and are compared with every Forgejo's secret.
- **A delivery speaks only for its own host.** Its repository is named from its own host and `full_name`, and the delivery is refused unless one of the Forgejos whose secret signed it was added for that host: whoever holds one Forgejo's secret (its administrators, say) can't make the runtime look at another's repositories, or GitHub's, nor fire waits on them. Its id is kept per host. A Forgejo signs `X-Hub-Signature-256` as well, so GitHub's path refuses a delivery that says it's a Forgejo's.
- **A delivery speaks only for the user whose secret signed it.** Unlike a GitHub App's secret, which the operator sets once, each user sets their Forgejo's, so anyone with an account could sign one. A delivery is taken only about a repository the signing credential's token reaches, and fires only that owner's waits. What follows pull requests, proposals and work items still looks again at it whoever's watch it is, but only through its own token and as it would at a poll, so a forged delivery makes it look early and nothing more; and a Forgejo's deliveries don't slow polling down, as GitHub's do.
- **Checks are commit statuses.** A Forgejo has no check runs and sends no event for a status, so its own CI's runs and jobs finishing stand for them; the statuses of anything else are seen by polling.
- **Skills** come from a Forgejo with one of the owner's tokens for its host, as sessions' reads do.
