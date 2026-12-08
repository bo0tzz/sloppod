# 39. Sessions keep cloning from GitHub until a clone costs enough to need mirrors

- Status: Accepted
- Date: 2026-12-08

## Context and Problem Statement

[ADR 19](0019-repositories-from-runtime-mirrors.md) chose runtime-managed mirrors on 2026-10-26, before any session had run. The runtime would keep a bare mirror of each granted repository. Sessions would clone from it (`--filter=blob:none`, `pushurl` at the real remote), and work in progress would be snapshotted to `refs/sloppod/wip/<session>` on the mirror. Only part of that was built. The supervisor makes a full clone from GitHub, through the authorizer, into the session's workspace volume. There are no mirrors and no snapshots ([#73](https://github.com/bo0tzz/sloppod/issues/73)).

Since then, [ADR 38](0038-several-runtime-replicas.md) decided that the runtime runs as several replicas. A mirror on the runtime's own volume no longer has one obvious home. The owner chose to design #73 before building it (2026-12-08), and to measure first. This ADR decides:

- what mirrors would buy, measured;
- whether to build them now, and if not, what would make them worth it;
- the design for that day: where mirrors live, how sessions reach them while grants still decide what they read, and how they're refreshed;
- what work-in-progress snapshots are for, and whether they need mirrors;
- the order to build in.

### What a clone costs today

Measured on 2026-12-08 from a session pod: clones from GitHub went through the authorizer, as a session's do. The mirrors were bare mirrors on the pod's own volume, served by `git daemon` over loopback, so the mirror figures leave out the network hop between pods. Each figure is the median of three runs (two for the mirror with bitmaps). Bytes are the size of `.git/objects` after the clone.

| Repository | From | Kind | Time | Objects |
|---|---|---|---|---|
| bo0tzz/sloppod | GitHub | full (today) | 1.65 s | 9.4 MB |
| | GitHub | `--filter=blob:none` | 1.69 s | 3.6 MB |
| | GitHub | `--depth 1` | 1.09 s | 2.1 MB |
| | mirror | full | 0.62 s | 9.1 MB |
| | mirror | `--filter=blob:none` | 0.51 s | 3.6 MB |
| immich-app/immich | GitHub | full | 12.3 s | 330 MB |
| | GitHub | `--filter=blob:none` | 5.4 s | 78 MB |
| | GitHub | `--depth 1` | 3.6 s | 50 MB |
| | mirror | full | 8.0 s | 330 MB |
| | mirror, with bitmaps | full | 7.7 s | 330 MB |
| | mirror | `--filter=blob:none` | 3.1 s | 78 MB |
| | mirror, with bitmaps | `--filter=blob:none` | 2.6 s | 78 MB |

- **bo0tzz/sloppod is the repository sessions use.** Every session this one can see is on it: about 100 were active in the 52 hours to 2026-12-08 17:23. So the owner's sessions spend about a minute a day, in total, cloning. A mirror would save about 1 s of each 1.65 s clone.
- **immich-app/immich stands for a large repository:** about 12,000 commits, 3,800 files, 330 MB packed. Even there, a full clone from GitHub takes 12 s. A mirror saves 4–5 s of it. Most of what's left is the client's own work, indexing and checking the pack it received, which a mirror doesn't change. Checking out the tree takes 0.4 s of it.
- **A partial clone doesn't need a mirror.** GitHub serves `--filter=blob:none` itself. For immich, that alone takes the clone from 12.3 s to 5.4 s and the objects from 330 MB to 78 MB. That is more than a mirror saves on a full clone. For sloppod it saves nothing, since 9 MB is fast either way.
- **A mirror of a GitHub repository is bigger than a clone.** `git clone --mirror` takes `refs/pull/*` too: immich's mirror is 677 MB, twice its clone, with 14,800 refs. A mirror for sessions would fetch only branches and tags. Creating one takes 25 s for immich, and a refresh with nothing new takes 0.5–0.7 s.
- **The checkout is a small part of a session's volume.** An earlier session measured a fresh volume at 2.2 GB: 1.5 GB of `~/.rustup`, about 650 MB of mise's tools and cache, and 18 MB of repository (2026-12-07, session `ca456cbc:1180865`). A build's `target/` adds several GB. Mirrors with partial clones would save at most the repository's blobs per volume: a few MB for sloppod.
- **Not every start clones.** A woken session keeps its volume. A sub-session with `workspace: "copy"` starts from its parent's volume. Only new sessions and resumed archived ones ([ADR 25](0025-session-lifecycle.md)) clone.
- **Rate limits haven't come up.** No session or log has reported GitHub refusing or throttling a clone.

Since [#700](https://github.com/bo0tzz/sloppod/pull/700) (merged 2026-12-07), each start is traced (`sloppod.session.start`), with the supervisor's `clone` stage. A report on them is planned after 2026-12-14. This ADR measured clones from a pod instead.

## Considered Options

1. **Build mirrors now**, as ADR 19 describes.
2. **Don't build mirrors now.** Sessions keep cloning from GitHub. Mirrors come back when a measured trigger fires, with their design settled here.
3. **Drop mirrors altogether**, and remove them from ADR 19 without a design.

## Decision Outcome

**Chosen: don't build mirrors now (2).**

- They would save about a second per session start on the repository sessions use. The rest of a start (placing the pod, installing tools, starting the agent) is where warm pods ([#225](https://github.com/bo0tzz/sloppod/issues/225)) look for time.
- They would add a component to run, back up and keep fresh. They would also add a second path by which private code reaches a pod, and that path needs the same checks as the authorizer's.
- For a large repository, a partial clone from GitHub buys more than a mirror does, for one flag.

Dropping mirrors without a design (3) would leave the next session to redo this work when a large repository arrives. The design below is short, and it isn't built.

#73 is closed as not planned, pointing here, and the item to build mirrors is dropped. Work-in-progress snapshots are decided separately below, because they don't need mirrors.

### When to come back to this

Any one of these is a trigger:

- **The `clone` stage's median is over 10 s** in the start traces for a repository on which sessions start daily.
- **GitHub throttles or refuses clones** from the cluster.
- **Sessions need a git remote the authorizer can't reach per request**, such as a server inside another network.

The first response to a slow clone is the cheapest one: a partial clone from GitHub (step 1 below). Mirrors come after that, if the clone is still slow.

### The design, for when a trigger fires

**A mirror is a seed for the first clone, not the session's origin.**

- The supervisor clones from the mirror. Then it points `origin` back at the real remote and fetches from it, with its session's token, through the authorizer, as now. Everything after that goes to GitHub, as today: fetches, lazy blob fetches of a partial clone, and pushes.
- **The session's starting commit comes from GitHub, never from the mirror.** A fetch only moves remote-tracking refs. A clone's `HEAD` and working tree stay at whatever the mirror had. So the supervisor resolves where the session starts by fetching it from the real remote, and only then creates the session branch and checks out its tree:
  - the session branch, if it exists on GitHub;
  - otherwise the base branch the session names;
  - otherwise GitHub's `HEAD` (`git fetch origin HEAD`), so a default branch that moved, or was renamed, since the mirror's last refresh is followed.

  This is the path a copied workspace already takes (`check_out_session_branch` with `copied`): a seeded clone is treated as copied, and the mirror's `HEAD` is never used.
- So a session never starts from a stale mirror. The follow-up fetch costs only what changed since the mirror's last refresh.
- No `pushurl` split is needed, and nothing a session does later depends on the mirror being up.
- ADR 19 made the mirror the origin. That would put every later fetch, and every blob of a partial clone, behind the mirror and its access check. It would also make staleness a question for every fetch.

**Where mirrors live: a separate `git-cache` StatefulSet,** with one replica and its own PVC.

- ADR 38's runtime replicas can't share a ReadWriteOnce volume. A ReadWriteMany one would need locking between pods writing to the same repository.
- A mirror per replica multiplies the storage and the refreshes. Each replica would also start cold after every roll, about ten times a day.
- The cache is only a cache. If it's down, or doesn't have the repository yet, the supervisor clones from GitHub, as it does today. So it needs no redundancy.

**How sessions reach a mirror while grants still decide what they read.**

- Session pods don't reach the cache directly. Every runtime replica serves a git endpoint, `/git/<host>/<owner>/<repo>`, authenticated like the supervisor's other runtime calls. It proxies `git-upload-pack` to the cache.
- Before serving, the endpoint makes the authorizer's decision for that session and repository. It uses the same code (`policies/github.rs`'s upload-pack branch), not a copy. A repository the session holds a grant for is read with the token the authorizer would mint for that session. Any other repository is read anonymously.
- It then asks GitHub for the repository's refs (`info/refs`) with that token. Only a successful answer lets the session read the mirror. This takes about 0.5 s. It makes GitHub's own answer, for this session's credential, the check for every clone. A private repository stays readable only to sessions whose own credential can read it, even if another owner's session filled the mirror.
- Mirrors hold branches and tags only. They never hold `refs/pull/*`, and they never hold anything a session wrote. So anyone who passes the check can read everything in a mirror, and nothing in it is private to one session or one owner.

**Refreshing:**

- **Webhooks:** a `push` delivery for a mirrored repository, through #204's receiver, refreshes its mirror (`git fetch --prune`, branches and tags).
- **A schedule:** every mirror is refreshed hourly. A mirror nothing has cloned from in 14 days is deleted.
- **On demand:** a clone of a repository the cache doesn't have yet goes to GitHub, and the cache mirrors the repository in the background for the next clone. A clone never waits for a refresh. The follow-up fetch from GitHub makes up for any staleness.
- **Credentials for refreshing:** a public repository is fetched anonymously. A private one is fetched with an installation token of an owner's GitHub App that covers it. If no App covers it, the mirror is refreshed only when a clone needs it, with that session's token.

### Work-in-progress snapshots

ADR 19 put snapshots on the mirror, at `refs/sloppod/wip/<session>`. They don't belong there:

- A mirror is shared by every session that can read the repository, and by every owner. A hidden ref (`transfer.hideRefs`) is left out of the ref list, but its objects can still be fetched by id: a partial clone's lazy fetches need the server to allow that. One session's half-done work would be readable by any other session, including another owner's.
- Snapshots also don't need a mirror. They need somewhere the runtime keeps per session, as it keeps transcripts.

**What they're for:** losing nothing when a session's volume goes away while it holds work it hasn't pushed.

- **Archiving.** Today a parked session whose last checkout report shows unpushed work is never archived by itself (ADR 25, 2026-12-05), so it keeps its volume until the owner acts. With a snapshot, it could be archived like any other, and its work restored when it's resumed.
- **A lost volume:** a Ceph failure, or a claim deleted by mistake.

**Not built now.** Nobody has measured how many parked sessions are held back from archiving by unpushed work, or how much volume they hold. The owner reported 1.6 TB across 274 volumes (2026-12-07). Work item `01a256b3-fc5f-7779-b5f7-1b30c4ee87da` measures how much of that is held this way. Snapshots get built if it's a real share.

**The design, for when they are:**

- **When:** with the final checkout report, as the pod stops (ADR 25's `checkouts_final`), and only if that report shows unpushed work. Not at the end of every turn: the volume keeps the work while it exists, and the report already says when there's something at risk.
- **What:** the supervisor commits the working tree to a commit object, without touching the index or `HEAD`. It uses a temporary index, so untracked files that aren't ignored are included, which `git stash create` would leave out. It makes a `git bundle` of that commit and every commit not on a remote, and sends it over the link, as it sends transcript files.
- **Where:** stored with the session by the runtime: in Postgres like transcripts, or on the blob store once that exists (work item `01a24a8a-d7c0-7080-a702-978d2a10a5dc`). A snapshot over 100 MB isn't stored. Its session then stays held from archiving, as today.
- **Who reads it:** only that session, and its owner. A resumed session gets the bundle unpacked into its new checkout, on a local branch `sloppod/wip`, and its agent is told it's there. The owner can download it from the session's page. It is never pushed to GitHub or to a mirror.
- **How long:** a snapshot replaces the session's previous one. It is deleted when its session is purged, or when a later checkout report shows the work all pushed.

### Built in steps, once a trigger fires

1. **Partial clones from GitHub:** a per-repository setting for `--filter=blob:none`, with no mirror. Measure the `clone` stage again. If it's under the trigger, stop here.
2. **The git cache and the endpoint:** the `git-cache` StatefulSet and the chart's values for it, the runtime's `/git` endpoint with the shared authorizer decision and GitHub's ref check, and the supervisor seeding from the cache with GitHub as the fallback, and taking its starting commit from GitHub as a copied workspace does. Tests check that a session without a grant of a private repository is refused, whoever filled the mirror, and that a session seeded from a stale mirror starts at GitHub's default branch.
3. **Refreshing:** webhook refreshes, the hourly schedule, background mirroring of new repositories, and deleting unused mirrors.

Snapshots are built on their own, after their measurement, and in either order with the above:

1. Measure the parked sessions held from archiving by unpushed work, and the storage they hold.
2. If that's a real share, build the supervisor's bundle on the final report, the runtime's storage of it, restoring it on resume, and archiving sessions whose snapshot is stored.

### Consequences

- Good: no new component to run, now. Session starts keep their one dependency for code, GitHub through the authorizer.
- Good: the trigger is measured from the start traces that already exist, so the decision comes back with numbers, not a guess.
- Good: the design for that day keeps origin at GitHub, so a stale or missing mirror costs time, never correctness or access.
- Good: snapshots no longer depend on mirrors, and no longer put one session's work where others can read it.
- Bad: each start still downloads its repository from GitHub. For sloppod, that is 1.6 s and 9 MB.
- Bad: sessions on a large repository pay for its clone until someone turns on step 1 for it.
- Bad: a parked session with unpushed work keeps its whole volume until snapshots are built or the owner acts.

## More Information

- Issue: [#73](https://github.com/bo0tzz/sloppod/issues/73). Design first, chosen by the owner on 2026-12-08.
- This ADR replaces ADR 19's mirrors and its work-in-progress snapshots. The rest of ADR 19 is built and stays: the clone through the authorizer, pushes limited to the session branch, access checked per request, and the workspace volume. ADR 5, ADR 10 and ADR 17 mention snapshotting work in progress to the runtime. That now means the snapshots described here, which aren't built.
- Measured from session `726f933f` with git 2.47.3. Times are wall-clock times of `git clone -q`, including the checkout. The mirrors were served by `git daemon` with `uploadpack.allowFilter` set. They were repacked with `--write-bitmap-index` for the "with bitmaps" rows.
