# Deploying sloppod

sloppod ships as an OCI Helm chart, `oci://ghcr.io/bo0tzz/charts/sloppod`, published from `main` together with two images:

- `ghcr.io/bo0tzz/sloppod`: the runtime and UI
- `ghcr.io/bo0tzz/sloppod-session`: the session image with the supervisor, the Claude Code adapter, mise and the memini plugin.
  A new session image reaches running sessions as they go quiet: a session idle for 15 minutes, with no turn, nothing queued, no open request and none of its agent's commands running, whose pod runs another image, gets a new pod, and its agent resumes the conversation.
  While any session pod can't be placed for lack of resources, no pod is replaced (#454).
  An open `ask_user` question doesn't hold it up: the runtime keeps it, and its answer reaches the agent in the new pod.
  A session whose agent was asked to make room (once its pod is over a day old, and once per pod: every merge to main publishes an image) gets one once it has been quiet for a minute, checked every minute.
  A session whose supervisor predates reporting its commands waits for 2 hours of quiet instead

Releases are `v<version>` tags: chart `<version>` on images tagged `v<version>` (and `latest`).
Every commit on `main` also publishes, once CI has passed on it, chart `<last release, next patch>-main.<run>` (e.g. `0.1.1-main.12` after `v0.1.0`) on images tagged with the commit (and `main`); a commit whose CI fails or is cancelled publishes nothing, and neither does one whose CI finishes after a newer commit has landed (that one publishes once its own CI passes).
Semver ranges without a prerelease part skip those.
A release commit sets the version in `Chart.yaml` and `Cargo.toml`; the tag has to match both.
Installing the chart from a checkout instead needs `image.tag` and `session.image.tag` set, because the in-repo `appVersion` isn't an image tag.
Each image records what it was built from, and the runtime reports it: a page's version shows a dot when the runtime serving it is a different build, so a tab left open across a deploy can be reloaded into the new bundle ([#448](https://github.com/bo0tzz/sloppod/issues/448)).

## Cluster prerequisites

- **Cilium with CiliumEnvoyConfig support:** Cilium's own Helm value `envoyConfig.enabled=true` (not a sloppod value).
  `dev/cilium-values.yaml` is a known-good Cilium configuration.
  Nodes need `net.ipv4.conf.all.src_valid_mark=0`, or every L7 redirect is dropped ([ADR 11](adr/0011-enforcement-at-the-pod-boundary.md)).
- **Session DNS:** sessions may look up only the hosts they may reach and names under the cluster domain (`clusterDomain`, default `cluster.local`); Cilium's DNS proxy refuses the rest.
  A session holding `web:read` may look up any name while it holds it: what it may reach is then decided per request by the authorizer, whose rule for `web:read` reaches only public addresses outside the cluster.
  Resolvers stop at a refused search-list expansion, so if nodes add search domains of their own to pods' `resolv.conf`, set Cilium's `dnsProxy.dnsRejectResponseCode=nameError`, or sessions can't resolve anything outside the cluster.
- **Fast failure for refused connections (recommended):** Cilium's `policyDenyResponse=icmp` (experimental in 1.20) answers egress that policy refuses with an ICMP Destination Unreachable instead of dropping it.
  Session policies let that ICMP in.
  Without it, a connection to a host the session can resolve but not reach on that port, or to a bare IP, hangs until the client times out.
  Blocked names already fail fast, because they don't resolve.
- **agent-sandbox v1.0.14:** `https://github.com/kubernetes-sigs/agent-sandbox/releases/download/v1.0.14/sandbox.yaml`.
  Only the core `Sandbox` CRD and controller are needed.
- **Postgres**, e.g. a CloudNativePG `Cluster`.
  The chart reads a connection URI from a Secret, such as CNPG's `<cluster>-app` Secret, key `uri`.
  Postgres 13 or later, with the `pg_trgm` extension available (it's one of Postgres' contrib modules, which the usual images, CNPG's included, ship): a migration creates it for session search, which the database's owner can do without being a superuser since it's a trusted extension (CNPG's app user owns its database).
  Where the runtime's user can't create it, an admin runs `create extension pg_trgm;` in the database first.
  Each runtime replica opens up to 24 connections: 16 in its pool, and up to 8 more that it holds for locks across replicas (ADR 38).
  Postgres' `max_connections` needs room for that per replica, and for the pods a deploy adds while it rolls (Replicas and rolling deploys, below), plus whatever else uses the database.
- **An S3-compatible bucket** ([ADR 34](adr/0034-reaching-what-a-session-serves.md)), required like Postgres: Garage, MinIO or SeaweedFS in the cluster, or a cloud provider's bucket, set in `blobs.s3` (below).
  Give sloppod a bucket of its own: it takes every object there as its own, and one under a name it didn't write can make a listing fail or show up as another key (a folder marker `a/` lists as `a`).
  The runtime checks at startup that it can write to it (a blob of its own under `health/`, written, read back and deleted) and doesn't start otherwise.
  The access key needs to read, write, list and delete objects in it.
  `dev/blobs.yaml` is a single-node Garage with its bucket and key, for the dev cluster.
  The bucket holds:
  - **The agents' raw transcript files** (`transcripts/<session>/<segment>`): Claude Code's JSONL, which a resumed session's pod is given back ([ADR 1](adr/0001-sessions-decoupled-from-directories.md)).
    The supervisor's syncs go to Postgres first, and a job moves each file's tail onto the bucket in segments of up to 16 MiB once it passes 4 MiB or the file has been idle for 10 minutes.
    Rows from before this, kept whole in Postgres, move the same way, a batch at a time, after an upgrade.
    These are not a cache: a session whose segment is gone can't be resumed with its agent's context.
    **Back the bucket up as you back up Postgres**, and put no lifecycle rule on `transcripts/`.
    Take the Postgres backup first and the bucket's after it: segments are never rewritten, and the runtime deletes one the database stopped counting (its file was replaced, or its move was cut off) only 7 days later, so a bucket copied after the database, within 7 days, has every segment that database counts on.
    Bytes moved in between are still in the restored database's tails; their objects stay in the bucket, unused by the restored database, and the runtime moves those bytes again under new keys.
    Nothing deletes those objects, and don't delete anything under `transcripts/` by hand: another backup or restore point may count on it.
    A restored database also brings back moves that were under way when it was taken, and the runtime deletes their objects once they're 7 days old, though a later backup may have them as live segments.
    So when you restore Postgres and you might still want a later backup or restore point after it, copy the bucket first and point the restored runtime at the copy, keeping the original for those.
    The same 7 days cover a point-in-time restore of Postgres against the bucket as it is: restoring to further back needs the bucket's objects as they were then too (from a bucket backup taken after that point, or versioning that keeps deleted objects that long).
    They stay as long as the session's row does, deleted and purged sessions included, as they did in Postgres.
    For size, expect what the `transcripts` table held before (`select pg_size_pretty(sum(octet_length(content))) from transcripts;`) and growing at its rate: a few MB for a short session, tens of MB for a long one.
    After the move, the table keeps only tails under about 4 MiB per active file, and Postgres frees the space as it vacuums.
    **Upgrade without overlap:** an older runtime reads a row as the whole file, so no runtime from before this release may run alongside one from it.
    The chart used `Recreate` then; it rolls runtime pods now, so upgrading from a release before that one stops the old runtime first (Replicas and rolling deploys, below).
  - **Copies of the files sessions show the user** (`show_user`, ADR 34), one object per shown file (`shown/<session>/<shown id>`, up to 25 MB each and 100 MB a session), so a parked session's chat can still show them.
    That's a cache: the runtime reads a file again from its session while that runs, treats a missing object as "no copy kept" whatever removed it, deletes a session's objects when it's purged, and sweeps objects whose record has gone every hour, so the copies under `shown/` need no backup.
    A lifecycle rule that expires objects under `shown/` after a while (30 days, say) is safe, and bounds what parked sessions keep.
  - **Files users upload to a session** (`docs/api.md`), one object per file (`uploads/<upload id>`), from the upload until the session's supervisor has written it into the pod.
    These aren't a cache: they're the only copy of a file waiting to be delivered, so losing them loses the attachments of messages not yet delivered; their agent is told each file didn't arrive, and the user uploads it again.
    The runtime deletes each object once its file is written, and an hourly sweep deletes those nothing waits for any more (a day after a file was uploaded or last linked, unless a queued message or first message still links it, or once its session is purged).
    They're short-lived, so backing them up buys little: a restored bucket holds only what was waiting when the backup ran, and a file missing from it is told to the agent the same way.
    Put no lifecycle rule on `uploads/`.

  Versioning can stay off: transcript segments are written once and never replaced, uploads are deleted once delivered, and everything else is a cache, so a backup of the bucket covers what versioning would.
  With versioning on, every deleted or replaced object stays behind as a noncurrent version.
  A lifecycle rule keeps what deleting missed from piling up: startup checks whose cleanup failed (`health/`, after a day) and copies of long-archived sessions (`shown/`, e.g. after 30 days).
  Never add one for `transcripts/` or `uploads/`.
  S3, MinIO and Garage all take it through the S3 API:

  ```sh
  aws s3api put-bucket-lifecycle-configuration --endpoint-url "$S3_ENDPOINT" --bucket sloppod --lifecycle-configuration '{"Rules": [
    {"ID": "health", "Status": "Enabled", "Filter": {"Prefix": "health/"}, "Expiration": {"Days": 1}},
    {"ID": "shown", "Status": "Enabled", "Filter": {"Prefix": "shown/"}, "Expiration": {"Days": 30}}]}'
  ```

  On a bucket that has to keep versioning on, give both rules `"NoncurrentVersionExpiration": {"NoncurrentDays": 1}`, and a rule with `"Expiration": {"ExpiredObjectDeleteMarker": true}` for the delete markers.
  Segments of transcripts that were replaced are deleted too, so `transcripts/` can have a rule with only `NoncurrentVersionExpiration`, never `Expiration`.
- **A default StorageClass** with `ReadWriteOnce` volumes, or set `session.storage.storageClass`.
  Each session gets its own volume.
  Set `allowVolumeExpansion: true` on it so a session's volume can grow before it fills up (#479, below); without it, sessions that run out of room are told so and keep working until they're full.
  Have it support **cloning** (`PersistentVolumeClaim` volume data sources, `CloneVolume` on a CSI driver) so a sub-session can start from a copy of its parent's volume ([#478](https://github.com/bo0tzz/sloppod/issues/478), below); where it doesn't, those children are placed with a fresh volume — which the parent is told when it spawns them — and install their own tools and caches.
- **Network policies:** if the namespace has default-deny policies, allow:
  - session pods → the runtime on port 8080
  - Cilium's Envoy → the runtime's pods on port 9001 (`ext_authz` and the listeners' access log, through the endpoints of the Service `<release>-authz`, which Cilium hands Envoy, so it reaches every replica; Envoy runs on the host network, so it shows up as `host`/`remote-node`), and the kubelet → port 8080 for probes
  - the runtime's pods → each other on port 8083 (`peers`, the peer link between replicas, [ADR 38](adr/0038-several-runtime-replicas.md))
  - the runtime → the Kubernetes API, GitHub, Postgres and the bucket

  sloppod writes its own CiliumNetworkPolicy per session pod.
  The chart always applies its own: the runtime's ingress (the ports above, and `networkPolicy.httpFrom` to the API, by default `[cluster, ingress]`) and, with the tool store, its installer's egress (below).
  There's no value that turns them off.
  **Upgrading from a release that had `networkPolicy.enabled`:** a deployment that set it to `false` gets both policies on upgrade, so check that `httpFrom` covers whatever reaches the API (an ingress controller in the cluster is `cluster`; one outside it needs `world` or its own entity), and drop the stale value.
- **Room for session pods:** each session pod requests memory equal to its limit, at the same priority as the others, so Kubernetes doesn't preempt one for another.
  It starts at `session.memoryFloor` (1Gi) and grows in place, a `session.memoryStep` (1Gi) at a time, up to `session.memory` (4Gi), ahead of need ([ADR 39](adr/0039-session-memory-grows-in-place.md), below).
  A floor at or above `session.memory` places every pod at `session.memory`, never resized.
  An owner's utility session, which runs the runtime's judgements ([ADR 26](adr/0026-runtime-inference.md)), requests `session.utilityMemory` (1Gi) instead.
  `session.priorityClassName` sets that priority for all of them, and `priorityClassName` the runtime pod's, so a busy cluster doesn't preempt what every session depends on; the chart doesn't create either PriorityClass, so it has to exist already.
  A session pod already running keeps the priority it was placed with, so changing `session.priorityClassName` mixes old and new until each is placed again, and a new session at a higher class can preempt a running one meanwhile: park the live sessions before changing it (they take the new class when they wake), or give the new class `preemptionPolicy: Never`.
  When a session's pod can't be scheduled for lack of resources, the runtime parks quiet sessions to make room for it and holds back image rolls ([ADR 25](adr/0025-session-lifecycle.md)); the session shows why it waits.
  It parks as many as free the memory the pod asks for, counted together across nodes, and parks no more while any parked session's pod is still going: if the pod still waits once they've gone, more park.
  A pod short of something other than memory (`cpu`) makes one session park at a time, as memory doesn't say how much of that parking frees.
  When a node has no room for a session pod's growth (its resize is `Deferred`, ADR 39), it parks quiet sessions on that node only, as many as free what the growth adds, and none more while a parked session's pod on that node is still going; what they free beyond it counts for pods waiting to be placed; for an `Infeasible` one, which no room on its node can fit, it parks none.
  A parked session's pod still going holds off more parks, for pods to be placed and for growths alike, for at most 5 minutes after its deletion was asked for, so one stuck on a lost node doesn't hold them off for good.
  A utility session isn't parked to make room: the next judgement would only wake it to wait for room itself.
  Size the nodes for the sessions you expect to have working at once; parked ones take no room.
  The runtime reads pods' `PodScheduled` condition, through its watch on session pods.
  Cargo in a session runs one job per GiB of `session.memory` (at least 2; `CARGO_BUILD_JOBS` in the pod), the most it can grow to rather than what it starts with, and rather than one per CPU of the node, so a fresh build of a large dependency tree fits the pod: sloppod's own peaked at about 4.9 GB with 20 jobs, 3.6 GB with 8 and 2 GB with 4.
  A session container that goes over its memory is killed whole, not just its largest process (Kubernetes puts every process in it in one OOM group), and the kubelet starts it again: the agent and all its commands end.
  The agent starting again within 10 minutes of that is told so, and why (`OOMKilled` and the memory limit, or the reason and exit code the kubelet gives), from the container's last state in the runtime's watch on session pods.

## Secrets

The chart needs three existing Secrets; it creates none.

| Value | Key | Contents |
|---|---|---|
| `database.existingSecret` | `uri` | Postgres URI. |
| `masterKey.existingSecret` | `master-key` | 32 random bytes, base64 (`openssl rand -base64 32`). It encrypts the credentials sloppod stores ([ADR 21](adr/0021-credentials-live-in-the-runtime.md)); losing it makes them unreadable. |
| `blobs.s3.existingSecret` | `access-key-id`, `secret-access-key` | The bucket's access key (`blobs.s3.accessKeyIdKey` and `blobs.s3.secretAccessKeyKey` name other keys). |

Everything else is added in the UI, under Settings, after the first login:

- **A Claude account:** a long-lived token from `claude setup-token`.
  It stays in the runtime; session pods only see a placeholder.
- **A GitHub App:** its app ID and private key (PEM).
  Sessions act through it, commit as its bot user (`<slug>[bot]`), and it opens approved pull requests and files approved issues, so it needs **Contents: read & write**, **Pull requests: read & write**, **Issues: read & write** and **Metadata: read**, installed on every repository sessions may work on.
  With **Workflows: read & write** as well, sessions can also push changes to `.github/workflows`; without it, GitHub refuses those pushes.
  With **Actions: read & write**, sessions can re-run failed jobs of workflow runs on branches they may push, such as a flaky check; without it, the authorizer refuses those re-runs.
  The repositories a first message can pick from are its installations.
  (`sl0pz`, the app sloppod itself is developed with, has these on `bo0tzz/sloppod`.)
- **The GitHub App's webhook, optionally** ([#204](https://github.com/bo0tzz/sloppod/issues/204)): without it, the runtime polls GitHub for what changes on the pull requests it opened, every minute (every 30 seconds for those waiting to merge).
  With it, it looks as GitHub tells it, and polls every five minutes as a backstop.
  In the App's settings, turn the webhook on, set its URL to `https://<sloppod's host>/webhooks/github` and a secret (`openssl rand -hex 32`), and subscribe to **Pull request**, **Pull request review**, **Pull request review comment**, **Pull request review thread**, **Issue comment**, **Check suite**, **Status**, **Push** and **Issues** (for the issues work items link to); Check suite and Status need the **Checks: read** and **Commit statuses: read** permissions, and without them checks finishing are only seen by the backstop.
  For sessions' waits on a pull request's checks (`wait_for`'s `pull`, see docs/api.md), also subscribe to **Check run** (with **Checks: read**) and **Workflow run** (with **Actions: read**), so each check or workflow finishing has the wait read the checks again; without them it reads them at a check suite or status finishing, and every five minutes.
  Then set the same secret on the App under Settings (**Set webhook secret**).
  The path has to reach the runtime without signing in (see [Exposing the UI](#exposing-the-ui)).
- **A Forgejo, optionally** ([ADR 40](adr/0040-forges.md)): its address and an access token, for repositories off GitHub.
  Any Forgejo the runtime and session pods reach over HTTPS on port 443 works, from version 15.
  Give sloppod an account of its own there, as the App is on GitHub:
  1. Make an account for it on the Forgejo, such as `sloppod-bot`.
  2. Add it as a collaborator with **Write** access to each repository sessions may work on, and to no others.
  3. Signed in as that account, make a token under Settings, Applications (`https://<host>/user/settings/applications`): choose **Specific repositories** and pick them, and give it the `write:repository` and `write:issue` permissions.
  4. Under sloppod's Settings, add the Forgejo with its address and the token, say it's a bot's account, and name its username and the repositories, since a token for specific repositories can't tell sloppod either.

  Sessions then get those repositories as they get the App's: named in a first message, picked, or asked for with `request_repository`, as `git.example.com/owner/name`.
  sloppod's own checks are all that keeps a session to the repositories it's granted there, since a Forgejo can't narrow a token for each session, so a token for specific repositories of an account that has only those limits what a mistake could reach.
  A token of your own account works too: say it's personal, and a session acts with it, as you, only where you name it or approve its request.
  For other repositories, make a new token for them and give it to the same credential with `PUT /api/v1/credentials/{id}/secret` and `repositories` (docs/api.md), so sessions' grants keep working.
  For now sessions clone, read and push there; proposing pull requests and issues comes later.
- **A Forgejo's webhook, optionally:** without it, the runtime polls the Forgejo for what changes on the pull requests it follows, and sessions can't wait on its events (`wait_for`'s `events`).
  Make a secret (`openssl rand -hex 32`) and set it on the Forgejo under Settings (**Set webhook secret** on its row).
  Then on each repository sessions work on, or once on the organization that owns them, add a webhook under Settings, Webhooks, **Add webhook**, **Forgejo**: its target URL `https://<sloppod's host>/webhooks/forgejo`, method `POST`, content type `application/json`, the same secret, and **All events**, or custom ones covering at least pushes, issues and their comments, pull requests with their reviews and synchronizing, and, with the Forgejo's own CI, its workflow runs and jobs (the CI's runs finishing are how sloppod hears of checks, since a Forgejo sends no event for a commit's status).
  A delivery is taken only signed with the secret of a Forgejo added for its repository's host, so the webhook's repository has to be on the host you added the Forgejo with.
  The path has to reach the runtime without signing in, as GitHub's does (see [Exposing the UI](#exposing-the-ui)).
- **A ChatGPT login, optionally:** for Codex reviews of proposals ([ADR 24](adr/0024-automated-review-before-human-review.md)).
  Log in with a fresh Codex home (`CODEX_HOME=$(mktemp -d) codex login`) and paste that directory's `auth.json`.
  The runtime keeps the tokens and refreshes them; refresh tokens are single-use, so don't use that login anywhere else.
  Sessions get a `codex` grant, and the authorizer attaches the token to Codex's API on `chatgpt.com`; session pods only see a placeholder.
- **memini, optionally:** its URL, an admin key, and your personal namespace (e.g. `personal/bo0tzz`; sessions read it, and those without a repository write under it).
  Only the runtime talks to memini, sessions go through it, so prefer the in-cluster address (e.g. `http://memini.slop.svc.cluster.local:8080`).
  The runtime uses the admin key only to mint one key per session ([ADR 22](adr/0022-memini-keys-per-session.md)).

## HelmRelease (Flux)

```yaml
apiVersion: source.toolkit.fluxcd.io/v1
kind: OCIRepository
metadata:
  name: sloppod
spec:
  interval: 10m
  url: oci://ghcr.io/bo0tzz/charts/sloppod
  ref:
    tag: "0.1.0"
---
apiVersion: helm.toolkit.fluxcd.io/v2
kind: HelmRelease
metadata:
  name: sloppod
spec:
  interval: 10m
  chartRef:
    kind: OCIRepository
    name: sloppod
  values:
    database:
      existingSecret: sloppod-db-app
    masterKey:
      existingSecret: sloppod-secret
    blobs:
      s3:
        endpoint: http://garage.storage.svc:3900
        bucket: sloppod
        region: garage
        pathStyle: true
        existingSecret: sloppod-blobs
    session:
      memory: 8Gi
```

The chart no longer has `session.directHosts`, and the runtime no longer reads `SLOPPOD_DIRECT_HOSTS` or takes `--direct-hosts` (#343): a runtime started with that argument exits as it starts, so remove it from a custom command line before upgrading.
A session holding `packages` reaches the built-in package hosts (`PACKAGE_HOSTS` in `crates/observe/src/config.rs`).
The old setting replaced that list rather than adding to it.
A deployment whose list left out built-in hosts finds sessions with `packages` reaching those hosts after the upgrade, and users' own hosts only add to it.
To keep the narrower boundary, take `packages` from the sessions concerned before upgrading and give them the hosts they need one by one.
A deployment that added hosts adds each under Settings instead, for all of a user's sessions, or lets a session ask for one with `request_grant` (`host`) when it finds it blocked ([ADR 11](adr/0011-enforcement-at-the-pod-boundary.md), 2026-12-10).
Those are exact names: a pattern (`*`) belongs in the built-in list, through a pull request.
Helm drops the value from an existing release without complaint.

The release name decides resource names.
With release `sloppod`, the runtime Service is `sloppod`, port `http` (8080).

### Replicas and rolling deploys

The runtime runs as `replicas` pods (2 by default) that share the sessions ([ADR 38](adr/0038-several-runtime-replicas.md)): each session is owned by one of them, and the others forward its calls there over the peer link (port 8083).
A deploy rolls them one at a time (`RollingUpdate`, `maxSurge: 1`, `maxUnavailable: 0`): the new pod is ready before an old one stops, and the stopping one drains, handing its sessions to the others, turns in flight included (below, "What else a stopping runtime does").
UIs reconnect to another replica and pick up where they were.
While old and new pods both serve, a page's own files can be asked of a pod of the other build: a file under `/_app/` that a pod lacks is a 404 there (only page routes get `index.html`), and the page loads itself again rather than show an error.
It tries that once a minute: if the load it tries asks a pod of the other build again, it shows SvelteKit's error page, and a reload then fixes it.
This needs the release that added it on both sides: in the roll to that release, the old pods still answer a missing file with `index.html`, and pages they served don't reload themselves.
With more than one replica, the chart adds a PodDisruptionBudget (`maxUnavailable: 1`), so a node drain takes one replica at a time, and prefers to put the replicas on different nodes (pod anti-affinity on `kubernetes.io/hostname`; an `affinity` value of your own replaces it).
One replica is still supported: it owns every session and nothing is forwarded; a deploy surges a second pod and hands the sessions to it, but a node going down or a crash leaves nothing serving until it is replaced.
Each replica needs its own Postgres connections (Cluster prerequisites, above), and so do the pods a deploy adds while it rolls.
Once a new pod is ready, an old one stops and drains, for up to `terminationGracePeriodSeconds` (75), still holding its connections; the Deployment no longer counts a terminating pod against `maxSurge`, so it starts the next new pod beside it.
With new pods that get ready sooner than old ones finish draining, several old ones can be draining at once, up to `replicas` of them: so a roll can have up to twice `replicas` runtime pods holding connections, and with the default two replicas, `replicas + 2`.
Leave room for that in Postgres' `max_connections`: with less, the next new pod can't connect while old ones drain, and fails its start until they have gone.
Leave room for at least one more in the cluster's capacity for the runtime pods (a quota, or a hard anti-affinity of your own on as many nodes as replicas), or the new pod never gets ready and the roll stalls, with one replica too.

During a roll, the old and the new release run against one schema at once, so migrations are expand, then contract (Rolling back, below).
**Upgrading from a release before #866** (session leases and the peer link) is done without overlap: those runtimes assume they're alone, and one running beside a newer replica would act on the same sessions.
Roll to a release between #866 and this one first (the chart still used `Recreate` then), or scale the runtime to 0, wait for its pods to be gone (`kubectl wait --for=delete pod -l app.kubernetes.io/component=runtime,app.kubernetes.io/instance=<release> --timeout=2m`), and only then upgrade.
A release before #880 doesn't drain on `SIGTERM`: rolling from it, its sessions are taken over once its heartbeat lapses, and their turns are cut off as in a restart.

**What a roll leaves between releases.**
While old and new replicas run side by side, a few things work only once the roll is done:

- **Peer calls.**
  A replica forwards a call on a session to the replica that owns it (ADR 38).
  A call a newer release added (a new `Call`) reaches an owner on the older release, which answers `Invalid` ("a call this replica doesn't know"), and the request that made it fails, as any refused call does.
  That lasts until the session's owner is on the newer release: as the older replica drains, it hands its sessions to the newer ones.
  The peer link's versions (`VERSIONS` in `crates/protocol/src/peer.rs`) are for a change to its frames, which neither side could read, and are still at their first; a new call doesn't need one.
- **The shared CiliumEnvoyConfig.**
  It's written by the replica that holds the listener's job, and a replica that takes the job accepts the config that's there at startup.
  So a release that changes its shape writes the new shape only once an older replica no longer holds the job: when that one drains and the job passes to a newer one.
  Until then, sessions' egress goes through the older shape, which the newer runtime has to keep answering.
- **Migrations** run as the first new pod starts, while the older replicas serve.
  Each statement waits at most 5 seconds for a lock (`lock_timeout`): one queued for a table's lock, as `alter table`'s is, holds every later query on that table behind it, so a migration waiting on a long transaction would stall the serving replicas.
  It gives up instead, rolls back and tries again a second later.
  The runtime doesn't serve its probes until its migrations are done, so contention that outlasts the chart's startup probe (36 failures, 5 seconds apart: about three minutes) gets the container restarted, and it starts trying again from the beginning.

### Rolling back

A release that breaks the path from sessions' Envoy listeners to the authorizer at upgrade is rolled back by Flux, through the chart's Helm test.
The runtime writes an egress canary with the shared listener: a pseudo-session named `canary`, with a session's policy and listener (built by the same code), on plain HTTP, selecting pods labelled `sloppod.dev/egress-canary: "true"`.
The test pod carries that label and sends one request to `http://192.0.2.1/` (an unrouted address; the listener takes the connection first).
Every answer the authorizer gives, allowed or refused, carries the header `x-sloppod-authz`, and it refuses every canary request with a 403 and `x-sloppod-authz: canary`.
Envoy's own 503, when it can't ask the authorizer, has no such header; neither has a request that gets no answer at all; and a listener that names no session gets `deny`, not `canary`.
So the test passes only when Envoy reached the authorizer with the listener's session, which the readiness probe can't tell: on 2026-12-09, #755 left the runtime ready while every session's egress got Envoy's 503.
It doesn't check what only sessions' listeners have: TLS with the listeners' certificate, and the upstream cluster.
A release that breaks those isn't caught.
It tries again for `tests.egress.retryFor` seconds (120), since Cilium takes a moment to program a listener written by a runtime that has just started.

Turn it on in the HelmRelease:

```yaml
spec:
  test:
    enable: true
  upgrade:
    remediation:
      retries: 1
      strategy: rollback
      remediateLastFailure: true
```

With `test.enable`, a failed test fails the upgrade.
`remediation` then rolls it back and tries the upgrade once more (`retries: 1`).
If that fails too, `remediateLastFailure` rolls it back again rather than leaving the failed release in place.
`strategy: rollback`, and `remediateLastFailure` with `retries` above 0, are Flux's defaults; they're spelled out so they don't change unnoticed.
The test runs within the HelmRelease's `timeout` (5 minutes by default).
`helm test <release>` runs the same test by hand.
It covers only what breaks at upgrade: an outage that starts later, when the runtime dies hours afterwards or Cilium is upgraded, is for the alerts (`SloppodAuthorizerSilent`).

A rollback runs the previous runtime against what the newer one left behind: its database, the Cilium objects it wrote and the session pods it started.
What happens to each (checked on 2026-12-10, against #755 and the migrations up to `20261209220000`; the later migrations named below were read on 2026-12-14, not tried):

- **Migrations: the previous release starts on the newer schema, as long as migrations stay additive.**
  The runtime runs sqlx's migrator at startup with `ignore_missing` on, so a migration the binary doesn't know, as the newer release leaves it, is skipped rather than refused.
  Releases before this one have it off (sqlx 0.9's default): one fails with `VersionMissing` and crashloops, and those releases' chart uses `Recreate`, which Helm applies with the rollback: the newer replicas stop before the older runtime starts, so nothing serves then, not even the authorizer.
  So a rollback works only back to a release that has it.
  An applied migration that was edited since still fails the start with `VersionMismatch`: applied migrations are never edited.
  Migrations are expand, then contract (ADR 38): a release only adds (tables, nullable columns, columns with defaults, indexes), and drops, renames or tightens (`NOT NULL`, a constraint, a changed meaning) only what the release before it already stopped using.
  `AGENTS.md` sets the rule for every pull request.
- **The schema itself was mostly fine for the previous release before the rule.**
  Most migrations only add: tables, nullable columns, columns with defaults, indexes and triggers.
  The previous release ignores all of these.
  Two of the last 32 migrations before the rule broke the release before them.
  `20261206194119_drop_autopilot_suggest_left` (#685) dropped a column in the same release that stopped reading it, so the previous release fails every read of user settings.
  `20261209143429_branch_grants` (#771) renamed owners' `branch` capabilities and made `branch` a built-in name.
  The previous release still has the renamed definitions.
  A grant of the new built-in `branch` finds no definition of that name there (not tried).
  `20261210031857_direct_hosts` (#812) did the same for `host`: an owner's own capability named `host` became `host-<the start of its id>`, with its grants, grant requests, their standing approvals and autopilot's starting grants, and grants of `host` that no definition owned were deleted.
  Its other parts are additive for the release before it: the table `owner_hosts` (the hosts an owner lets every session reach), which it ignores, so those hosts are out of reach there, and a unique index of one `host` grant per host a session reaches, on `session_grants`, which only matters to grants of the built-in `host` that the release before doesn't make.
  Grants of the built-in `host` find no definition of that name there, as with `branch` (not tried).
  `20261214100311_kube_builtin` does the same for `kube`: an owner's own capability named `kube` becomes `kube-<the start of its id>`, with its grants, grant requests, their standing approvals and autopilot's starting grants, and leftover standing approvals and grants of `kube` that no definition owns are deleted.
  `20261214130346_kube_approvals_any_case` deletes every standing approval of requests for `kube` in any case, since approvals match without regard to case: those `Kube` or `KUBE` left by the first, and those an owner made for the built-in `kube` on a release that ran #898 without it.
  The owner approves again what they still want approved.
  A rollback keeps the new names, which the previous release reads as the owner's own capabilities, and the deleted rows stay gone.
  A grant of the built-in `kube` finds no definition of that name there: its RoleBindings stay until the release is rolled forward again, but its session loses the API server once the previous release rewrites its policy without the redirect (not tried).
- **Rows the newer release wrote.**
  Enum-like columns are text.
  Since the release that added `db::Readable`, the runtime reads values it doesn't know in them like this:
  - A session whose `kind`, `review` or `phase` it doesn't know is left out of the lists of sessions, with a warning that names it.
    So the sweep that claims the sessions nobody owns (ADR 38) and the periodic reconcile carry on with the others, and leave that session alone: an unknown phase is no longer read as `starting`, which placed its pod.
    Read on its own (opening it, its pod calling in), such a session is an error for that session only.
    Where leaving it out would act on it wrongly, the list fails instead: deleting a session with such a sub-session, and the storage page, which would show its volume as nobody's.
    A purge doesn't claim it.
  - A proposal whose `status` it doesn't know is left out of the lists of proposals the same way.
  - A work item whose state it doesn't know, or that has a link whose kind, role or status it doesn't know, is shown with the state it has stored.
    The rules don't settle it automatically, nor the item it's part of, so nothing overwrites the state the newer release set.
    (They read an unknown state as `open` only to judge the items around it, such as what it blocks.)
  - `work_items.wrapped_up` and `push_rechecks.pulls` fail the list that reads them, but not startup.
  - A proposal of a kind the previous release doesn't know stays approved, and nothing carries it out.
  - Everything else is read as raw JSON, or falls back to a default.

  A release before that one fails every list of sessions on an unknown `kind` or `review` (the sweep that claims the sessions nobody owns then doesn't place their pods or restore their queues, questions or limits), reads an unknown phase as `starting`, settles work items over states it doesn't know, and fails the list of proposals on an unknown status.
  So a rollback to such a release survives rows written by the newer one only while the newer one adds no new values to these columns.
- **Transcripts on the blob store** (`20261210020500_transcript_segments`).
  A release before it reads a transcript file's row as the whole file, while from this release on the row holds only the tail not yet moved onto the bucket.
  Rolled back past it, a resumed session would get only that tail, and the older runtime's resync would replace the row without resetting `sealed`, so a roll forward again would read the bucket's segments and the whole file after them.
  Before such a rollback, the files need to be put back together in Postgres; nothing does that yet.
- **View limits and "Open in …" publications** (`20261223095318_open_handlers`, ADR 34's 2026-12-23 note).
  A release before it ignores `publications.views_left`, so a link with a view limit serves without one until the newer release is back.
  It also takes the first live publication of a shown file for the file's link, so while a file has a live publication made to open it in an app (each lasts 10 minutes at most), that one can show on the file's card, and publishing the file again there moves both onto one snapshot, so the app's link serves the new bytes and takes any new expiry given (on this release it still answers only its one view).
  The same holds during a rolling deploy, while replicas of the earlier release are still serving.
  This release never deletes a snapshot a live publication still serves, but the earlier one does: if it revokes the app's link (its expiry, its revoke), the file's link loses its bytes and serves `404` until the file is published again.
  Revoking, retracting and the expiry sweep end them as usual.
- **Waits on a deploy or on a pull request's checks** (`20261213141734_wait_deployed`, `20261213143707_wait_pulls`).
  What they wait for is in columns a release before them doesn't read, so there such a wait is only its timer and its events: it ends when its time is up or one of its events comes, not when the build has the commit or the checks finish.
  Rolled forward again, the open ones carry on as they were; how a wait ended is free text, read as it is.
- **The shared CiliumEnvoyConfig is rewritten by the runtime that writes it.**
  A runtime from before #755 writes it at every start (server-side apply as `sloppod`, forced), so its own shape replaces #755's: a `STATIC` cluster on the main Service's `authz` port, with `backendServices` dropped.
  A runtime from #755 on writes it only when it takes the listener's job (ADR 38).
  At startup it accepts the one that's there, and writes its own once the newer replica's lease lapses, within about 20 seconds.
  Tried on kind on 2026-12-13 (`dev/rollback.sh`, in #873): 5823f4f (before #755) upgraded to #755, which wrote its shape (`backendServices` on `sloppod-peers`), then rolled back with #755's migration forgotten.
  The earlier runtime wrote the config again (a new certificate) in its own shape.
  A release that changes the listener's shape and the chart's Services together depends on this.
  Per-session policies and listeners are re-applied in the previous release's shape at startup, when it places every active session nobody owns, and then when a session's egress changes, reconcile finds them missing, or an idle pod is rolled to its image.
- **Session pods.**
  At startup the runtime re-applies the Sandbox of every active session nobody owns with its own session image.
  Idle pods on another image are rolled back to it as they go quiet, the same way a new image reaches them: each one's Sandbox is given the image first, as its owner may have claimed it as its supervisor linked, placing nothing.
  The supervisor link has no version check.
  Each side ignores message types and fields it doesn't know, and the runtime sends newer messages only when the supervisor's `Hello` says it can take them.
  So an old runtime works with a newer supervisor, and a new one with an older supervisor.
  Session pods' memory (ADR 39): a runtime from before the resize loop drops the supervisor's `Memory` readings, so a running pod can no longer grow from the floor it was placed at.
  The rollback brings back the earlier session image as well (unless `session.image.tag` is pinned: then park the live sessions instead), and that runtime replaces each pod on another image at its next quiet moment, at its fixed `session.memory`.
  Until then, a pod that needs more than it has runs out of memory, and the agent is told so after.
- **Helm.**
  `helm rollback` (and Flux's `rollback` remediation, which uses it) applies the earlier revision's manifests.
  It deletes resources that only the newer revision has, such as #755's headless `-peers` Service, and puts back removed fields, such as the main Service's `authz` port.
  Tried on 2026-12-13 with Helm 4.3.1 against a bare API server (envtest), on the charts of 5823f4f (before #755), #755 and #757: rolled back from #755, `-peers` went and `authz` came back on the main Service; rolled back from #757 to #755, `-authz` and `-peers` swapped; rolled back to before #755 from either, both were gone and `authz` was back.
  `-authz` comes back with a new ClusterIP each time, which nothing uses.
  The same rollback from #755 on kind (#873) left the Services as 5823f4f had them.
  (#757 replaced `-peers` with the ClusterIP Service `<release>-authz`, so a rollback across #757 swaps those two.)
  Nothing in the chart is `helm.sh/resource-policy: keep`.
  If the rolled-back runtime never gets ready, the rollback fails too: rolled back to a release from before `ignore_missing`, past a migration, Flux's remediation doesn't help.
- **The egress canary** is the runtime's, not the chart's: a rollback leaves its policy and listener in place, and a release from before it ignores them.
  They let nothing out, and a later release rewrites them.
- **Rolling forward again** after a rollback works: the newer release's migrations are already recorded, so nothing runs twice.
  The newer release's own tables (`session_live`, `push_rechecks`, …) keep what they held before the rollback.
  `session_live` counts only rows from live replicas, so that's safe.

`dev/rollback.sh` tries a rollback on kind, and CI's `images` job runs it on every pull request that changes the runtime, the chart or `dev/`, before `dev/e2e.sh`.
It installs the newest earlier main commit with published images (`:<sha>`, so the two revisions run different builds), upgrades to the commit under test, starts a session, and runs `helm rollback`.
Then it checks that the earlier runtime gets ready, the chart's Services are the earlier revision's again, the shared CiliumEnvoyConfig is back in the earlier runtime's shape, the earlier chart's Helm test passes, and the session still answers, with its egress answered by the authorizer (a 403), not Envoy's 503.
Last, it rolls forward again, and the session answers once more.
So a pull request whose migration the release before it can't start on fails there; new values in a column read strictly (above) fail only where the session writes them.
With `SLOPPOD_ROLLBACK_FROM` and `SLOPPOD_ROLLBACK_TO` it tries two published commits instead, without a session.
`SLOPPOD_ROLLBACK_FORGET_MIGRATIONS=1` deletes the newer one's migrations from `_sqlx_migrations` first, for a release from before `ignore_missing`.

## Model endpoints

Sessions can run Claude Code on models of any Anthropic-compatible endpoint ([#461](https://github.com/bo0tzz/sloppod/issues/461)), such as a [LiteLLM](https://github.com/BerriAI/litellm) proxy in front of other providers or a model served in the cluster.
Add one in Settings → Model endpoints: its base URL (e.g. `http://litellm.ai.svc.cluster.local:4000`), the model names it serves, and its key.
Its models are then offered wherever a model is chosen.
Sessions reach it through the runtime's sessions port, which adds the key, so the endpoint only has to be reachable from the runtime pod, by a cluster Service name or an internet host, over plain HTTP or HTTPS; nothing in the session's egress policy changes.
The session image has to be one from this release or later: its supervisor serves the `/inference` route the agent is pointed at, and older pods are moved onto the new image as they go quiet (above).

**A runtime restart during a turn on an endpoint model.**
Model answers stream through the runtime, so stopping it would cut them.
On `SIGTERM` the runtime stops taking new model requests (they get `503` with `retry-after`) and waits up to 60 seconds for answers in flight to finish before exiting; the chart sets `terminationGracePeriodSeconds: 75` to leave room for it.
An answer still streaming after that is cut.
Claude Code tries a cut answer again at once, and a refused or unreachable request again with backoff for about three minutes (checked against Claude Code 2.1.310), so a turn carries on once the next runtime is up: what it loses is the tokens spent on the cut answer, which the endpoint bills again.
The chart rolls its replicas, so the next one is up before this one stops, and waiting for answers only makes the roll take longer.

**What else a stopping runtime does (ADR 38, "Deploys").**
On `SIGTERM` a replica drains: its readiness probe (`/readyz`; liveness stays on `/healthz`) fails, and it marks itself `draining`, so it takes no session, job or row on.
Just before it marks itself, it starts ending no more waits, and lets those it is ending finish (for up to 5 seconds), so it can still claim a session no replica owns to tell it that its wait fired.
A webhook delivery that reaches it after that still ends the waits it fires, and another replica tells their sessions within a minute or so.
It stops its job runs and the background work it claimed rows for, and waits up to 20 seconds for them.
Once they have all stopped, and its gauges' reporting with them, it lets their leases and claims go, so the other replicas take them over at once.
If any is still going after the wait, it keeps every lease and claim and doesn't delete its replica row, so nothing taken over overlaps it: the other replicas take them over once its heartbeat lapses (20 seconds after it exits).
It then hands each session it owns whose agent is up to the live replica that isn't draining and owns the fewest, quiet ones first, while its agent keeps running, mid-turn or not.
A replica counts as one to hand sessions to only once it has bound the listener supervisors link to (a starting replica registers before that).
One whose row was forgotten writes it again as no such target, and becomes one again only if it isn't draining.
Its supervisor is sent there first (`Redirect`): it stops reading the agent and ends the link, so what it sent before is recorded by the old owner, and what the agent says after waits for the new one.
The old owner sends nothing on the link after the `Redirect`.
A queued message it would have sent as the next turn goes back to the queue, and the new owner sends it once its link is up.
A Stop or a command run in the pod that the link refuses then waits for the lease to move (up to 15 seconds), and goes to the new owner, on whichever replica it was made.
A command already sent to the pod isn't sent again: it fails as on a link that went.
The new owner holds such a command, up to 10 seconds, until its link has taken over the agent; a Stop made before then cancels the turn it takes over (up to 15 seconds after the Stop).
A permission answer doesn't reach the agent, whose supervisor still has the request waiting: the new owner asks it again.
Once the link's handler has finished with it (or after 5 seconds, when the replica drops it; a handler still busy 2 seconds after that keeps the session), and a turn or steer answered on it has stored what that settled, the session's lease moves in one statement (a session where that takes over 3 seconds stays).
The new owner's link waits up to 10 seconds for that lease rather than taking the session over, and is refused, to try again, if the old owner still has it by then.
A session it owns with no link is released instead, and the replica that needs it next claims it.
A session whose supervisor is still preparing its pod or agent, or whose agent the runtime is still initializing, would start the agent over on a redirect, so it stays, as do sessions not reached within 20 seconds: their leases go as the replica deregisters, and their supervisors reconnect through the Service to whichever replica claims them.
Then it closes its UIs' `/acp` connections with "going away" (1001), and they reconnect to another replica.
With no other replica to take them (a Deployment that stops its one replica before starting the next, as `Recreate` does), its sessions with a link stay where they are until it exits, and their supervisors reconnect to the next runtime as before; those without one are released as above.
Sessions on Claude or Codex aren't affected: they reach their providers through the egress listener, not the runtime.
Meanwhile it lets the model answers in flight on its endpoint proxy finish, for up to 60 seconds, and refuses new ones.
Its servers (the UI and API, the sessions' port, the authorizer and the previews) keep accepting all along, and for at least 8 seconds after `SIGTERM`: its endpoint's removal takes about that long to reach Envoy Gateway and Cilium, which send it requests until then.
Only once the drain is done and those seconds have passed do they stop accepting; the runtime waits up to 5 seconds for the requests in flight (the authorizer's connections get a GOAWAY, so Envoy opens new ones to another replica), and no later than 62 seconds after `SIGTERM`, so deregistering and sending its last traces still fit in the grace period.
What's still open after that, such as Envoy's access log streams, goes on until the replica exits.

**Context windows.**
Claude Code doesn't know an endpoint's models, so without a window it assumes its default and compacts against that, often far too early.
Give each model's window with the endpoint (Context windows, e.g. `deepseek-v4=1000000`); a LiteLLM operator model's comes from its `spec.info.maxInputTokens` (below).
Sessions get it as `CLAUDE_CODE_MAX_CONTEXT_TOKENS`, and Claude Code's auto-compaction follows it.
A model without one keeps Claude Code's default and its warning about it.
A manual endpoint that is a LiteLLM proxy isn't asked for its `/model/info`; give the windows by hand.

Sessions run Claude Code in `bypassPermissions` (docs/api.md), so it makes no auto mode classifier requests, to an endpoint or to Anthropic's API.

### With the LiteLLM operator

With the [LiteLLM operator](https://github.com/home-operations/litellm-operator) installed, its proxies and models are found by themselves: by default in sloppod's own namespace, or in the namespaces listed under `litellm.namespaces` (`[]` turns it off), and every user is offered each proxy's models.
Where the operator isn't installed, the runtime logs once, at info, that it found no LiteLLM operator CRDs, and looks again every 10 minutes, so installing the operator later needs no restart.
A session on one gets a `LiteLLMVirtualKey` of its own in sloppod's namespace, limited to its model, and the key goes when the session stops or is purged.
The chart then grants the runtime `get`, `list` and `watch` on `litellmproxies` and `litellmmodels` in those namespaces, and in its own namespace `get`, `list`, `create`, `patch` and `delete` on `litellmvirtualkeys` (an hourly sweep lists them to delete any no session holds) and `get` on Secrets, where the operator writes the keys it mints.

```yaml
# The HelmRelease's values, when the proxies aren't in sloppod's own namespace (the default):
litellm:
  namespaces: [ai]
---
apiVersion: litellm.home-operations.com/v1alpha1
kind: LiteLLMProxy
metadata:
  name: main
  namespace: ai
spec:
  # Virtual keys are minted through the proxy's admin API, with its database.
  apiAccess:
    masterKeyRef:
      name: litellm-secrets
      key: LITELLM_MASTER_KEY
  generalSettings:
    database_url: os.environ/DATABASE_URL
  envFrom:
    - secretRef:
        name: litellm-secrets
---
# A hosted model, through its provider's API.
apiVersion: litellm.home-operations.com/v1alpha1
kind: LiteLLMModel
metadata:
  name: glm-5-2
  namespace: ai
spec:
  modelName: glm-5.2
  params:
    model: openai/glm-5.2
    apiBase: https://api.z.ai/api/coding/paas/v4
    apiKeyRef:
      name: litellm-secrets
      key: ZAI_API_KEY
  info:
    maxInputTokens: 200000
    supportsFunctionCalling: true
---
# A model served in the cluster, e.g. by vLLM.
apiVersion: litellm.home-operations.com/v1alpha1
kind: LiteLLMModel
metadata:
  name: qwen3-coder
  namespace: ai
spec:
  modelName: qwen3-coder
  params:
    model: hosted_vllm/Qwen/Qwen3-Coder-30B-A3B-Instruct
    apiBase: http://vllm.ai.svc.cluster.local:8000/v1
  info:
    maxInputTokens: 131072
    supportsFunctionCalling: true
```

Sessions reach the proxy's Service (`main.ai.svc.cluster.local:4000` here) through the runtime, so the runtime pod needs to reach it; a session's own egress doesn't change.
A model is offered as soon as the operator would bind it to a proxy, and isn't any more once it wouldn't.
Each session's spend, from its key's `/key/info`, shows next to the usage meters with the user's total, and a budget per session set in Settings (Defaults for new sessions) is set as each new key's `maxBudget`, which LiteLLM enforces.

## MCP servers from the ToolHive operator

With the [ToolHive operator](https://github.com/stacklok/toolhive) installed, the MCP servers it manages can be found by the runtime ([#405](https://github.com/bo0tzz/sloppod/issues/405), [ADR 2](adr/0002-capabilities.md)).
It's off by default: list the namespaces the servers are in under `toolhive.namespaces`.
The runtime then watches `MCPServer`, `MCPRemoteProxy`, `VirtualMCPServer` and `MCPServerEntry` (`toolhive.stacklok.dev/v1beta1`) there, and the chart grants it `get`, `list` and `watch` on those four in each namespace.
Where the operator isn't installed, the runtime logs once, at info, that it found no ToolHive operator CRDs, and looks again every 10 minutes.

```yaml
toolhive:
  namespaces: [toolhive]
```

The first three run a proxy and give its in-cluster URL in `status.url`; each is available while its `status.phase` is `Ready`.
An `MCPServerEntry` is a remote server nobody here runs (`spec.remoteUrl`) and is available while its phase is `Valid`.
Entry headers that come from Secrets (`headerForward.addHeadersFromSecret`) are reported by name, since the runtime doesn't read the Secrets.
Every user is offered every server; offering grants nothing.

Settings lists what's offered under Capabilities → Offered servers.
One that's available and needs no credential needn't be added there: a session's Grants and the new-session card offer it beside the user's own capabilities, and granting it adds it as theirs, under the object's name.
Adding one in Settings takes a name (the object's, suggested), a description the agent sees with the grant, and, for an entry whose headers come from Secrets, a `token` credential naming one of those headers with the same value.
The definition then follows its object: sessions granted it are sent to wherever the object's URL is at that moment, its URL can't be edited, and while the object isn't `Ready` (an entry `Valid`) or is gone, it shows as unavailable and sessions' requests to it get `503` (see `docs/api.md`).

Sessions reach these servers through the runtime, so only the runtime pod has to reach them: the proxies' Services for the first three kinds, and an entry's `remoteUrl` itself.
The runtime sends no identity of its own, only the owner's token credential when the definition has one, so a ToolHive proxy without an `oidcConfigRef` answers anyone who reaches it; a NetworkPolicy letting only the runtime (and ToolHive's own vMCP, if you run it) reach the proxy pods keeps it that way.
An entry's `externalAuthConfigRef` and plaintext headers are applied by ToolHive's vMCP when it calls the entry, not by sloppod, which calls `remoteUrl` directly.

### Traces of sessions: mcp-victoriatraces as an `MCPServer`

[mcp-victoriatraces](https://github.com/VictoriaMetrics-Community/mcp-victoriatraces) lets an agent query VictoriaTraces, e.g. the traces of sessions' turns when the chart sends them there (Telemetry, below).
ToolHive runs it from its image, over stdio behind its proxy:

```yaml
apiVersion: toolhive.stacklok.dev/v1beta1
kind: MCPServer
metadata:
  name: victoriatraces
  namespace: toolhive
spec:
  image: ghcr.io/victoriametrics/mcp-victoriatraces:v1.6.0
  transport: stdio
  proxyPort: 8080
  env:
    - name: VT_INSTANCE_ENTRYPOINT
      value: http://victoria-traces.monitoring.svc:10428
```

Once it's `Ready`, Settings offers `victoriatraces` (`MCPServer toolhive/victoriatraces`); add it, then grant it to a session from its Grants.

### A remote server: kubesearch as an `MCPServerEntry`

A server someone else hosts needs nothing running here.
An entry belongs to an `MCPGroup`, which has to exist first:

```yaml
apiVersion: toolhive.stacklok.dev/v1beta1
kind: MCPGroup
metadata:
  name: remote
  namespace: toolhive
spec:
  description: Hosted MCP servers
---
apiVersion: toolhive.stacklok.dev/v1beta1
kind: MCPServerEntry
metadata:
  name: kubesearch
  namespace: toolhive
spec:
  groupRef:
    name: remote
  remoteUrl: https://beta.kubesearch.dev/mcp
  transport: streamable-http
```

The entry above sends no headers.
For a server that takes an API key in a header, give the entry `headerForward.addHeadersFromSecret` (`headerName: X-API-Key`, with its `valueSecretRef`); Settings then shows that it takes that header, and adding it asks for a token credential with it (Settings → Credentials → Capability tokens) holding the same key.

### A remote server through an `MCPRemoteProxy`

An `MCPRemoteProxy` runs a ToolHive proxy in front of a remote server, which is how to keep the remote server's credential in the cluster rather than with each owner: the proxy attaches it from a Secret, and the owner adds the server without a token credential.

```yaml
apiVersion: toolhive.stacklok.dev/v1beta1
kind: MCPExternalAuthConfig
metadata:
  name: analytics-token
  namespace: toolhive
spec:
  type: bearerToken
  bearerToken:
    tokenSecretRef:
      name: analytics-token
      key: token
---
apiVersion: toolhive.stacklok.dev/v1beta1
kind: MCPRemoteProxy
metadata:
  name: analytics
  namespace: toolhive
spec:
  remoteUrl: https://mcp.analytics.example.com/mcp
  transport: streamable-http
  proxyPort: 8080
  externalAuthConfigRef:
    name: analytics-token
```

Everyone offered it shares that credential, and anyone who can reach the proxy can use it, so this is where the NetworkPolicy above matters.

**A server that takes only OAuth** (GitHub's, Linear's, Notion's) can't be reached this way yet.
ToolHive's answer is an `MCPRemoteProxy` with its embedded authorization server (`authServerRef` to an `MCPExternalAuthConfig` of type `embeddedAuthServer`, and an `oidcConfigRef`): the proxy signs each user in to the remote server and keeps their tokens, but only for clients that sign in to the proxy first, in a browser, and present the token it issues.
sloppod's runtime is the client here and holds no such token, so its requests are refused.
Sloppod is the OAuth client for such servers instead: add the server's own URL as a capability and sign in to it from Settings (next section).
A server that also takes a static token (a personal access token or API key) can still be added with that, directly or through a proxy as above.

## MCP servers that take only OAuth

Most hosted MCP servers take only OAuth.
Sloppod signs in to them as the OAuth client ([ADR 21](adr/0021-credentials-live-in-the-runtime.md), 2026-12-08).
Each owner signs in to a server once, from its capability in Settings (**Sign in**), and the runtime keeps that sign-in as an `oauth` credential.
It attaches a fresh access token to every session request to the server, so no token enters a pod.
It needs one setting:

- **`publicUrl`**: sloppod's address outside the cluster, `https`, e.g. `https://sloppod.example.com`.
  Authorization servers fetch sloppod's client ID metadata document at `<publicUrl>/oauth/client` and send the owner's browser back to `<publicUrl>/oauth/callback`.
  The document's URL is sloppod's client ID at every authorization server, so changing `publicUrl` later makes sloppod a new client to them, and every owner has to sign in again.
  Without it, signing in is off, and Settings says why.
  `oauth.clientName` (default `sloppod`) is the name consent screens show.
- `GET /oauth/client` has to reach the runtime without signing in, as `/webhooks/github` does (see [Exposing the UI](#exposing-the-ui)).
  `/oauth/callback` stays behind the authenticating proxy: the owner's browser comes back to it signed in.

The runtime itself has to reach each server and its authorization server, since it signs in and refreshes from inside the cluster.
It uses the same address checks as for sessions' requests.
An authorization server that takes neither a client ID metadata document nor dynamic registration needs a client registered by hand: register one with the redirect URI `<publicUrl>/oauth/callback`, and give its ID (and secret, for a confidential client) on the sign-in form.
Tokens are refreshed only when a session needs one.
When a sign-in lapses (its refresh token was revoked or expired), the owner sees it in Settings and on the dashboard, and sessions are told to ask them to sign in again.

## The tool store (optional)

The tool store ([ADR 12](adr/0012-tooling-via-mise.md)) is one volume of the tools sessions' `mise.toml` files ask for, so each tool and version is downloaded and installed once for every session rather than once per session.
Only the runtime's installer writes it: on a session's request it runs a Job (`sloppod-tool-install-…`, with the session image) that mounts the store read-write, one at a time across the runtime's replicas.
The installer locks the requested versions itself, from mise's registry and upstream, and refuses a tool whose entry in the session's `mise.lock` disagrees, so one session can't poison a tool for the others.
It keeps its own lock of each tool in the store for a day.
Within that day, it doesn't lock a tool upstream again when the store has it installed from what that lock names and the session's lock agrees with it; otherwise it locks the tool upstream then and there.
The runtime mounts the store read-only and makes the same check itself, so it answers for such tools without starting a Job, and starts one only for the rest.
Once a kept lock is a day old, the next request for that tool locks it upstream again, so an asset upstream replaced under the same version is found then, if that lock succeeds.
So that no session waits on that, one replica renews the kept locks of the tools asked for in the last week a few hours before they age: every hour it looks for them and runs the installer Job on those due, one Job at a time.
A session that needs the installer while a renewal runs waits for that Job, as it would for another session's.
A tool upstream won't lock is refused on its own, without the rest of the session's tools.
It takes aqua, `github:`, `gitlab:`, `forgejo:`, packslip (for projects on GitHub) and core tools (node, rust and the like) without tool options.
Sessions mount the store read-only.
At start, a session on a repository with a `mise.lock` asks the installer for the repository's tools instead of installing them into its own volume, and mise runs them from the store (`MISE_SHARED_INSTALL_DIRS`).
A session keeps an answer with no tool refused for cause on its volume, and when it starts again (a wake) with the same request, and the store still records each tool it served as installed, it goes on from that answer without asking again; an answer that refused a tool as one the store doesn't take holds only until the runtime is upgraded, since which tools the store takes changes with it.
So a wake doesn't wait on the installer when the tools haven't changed, and a session that already had a tool keeps its build until its request changes, even if upstream has since replaced that version's asset.
A store entry the installer refuses because upstream has since replaced it is left out of the session's view of the store, so the old build doesn't run.
A tool the store doesn't take (an `npm:`, `cargo:`, `go:` or `pipx:` tool, one with tool options) installs into the session's own volume instead, only at its locked version and verified against the lockfile, as without the store; the store's build of such a tool without its options is left out of the session's view.
mise installs them from the repository's config as a plain `mise install` would, so a lock entry the config no longer asks for is refused, and a lazy tool (`lazy = true`) waits for its first use.
A tool the installer refuses for cause (a lock that disagrees with upstream, a store entry upstream has replaced, a failed download) isn't installed into the session's volume: the session starts without it, and its status says why, per tool.
Tools the agent adds later, and versions the store lacks, install into the session's own volume as before.
Rust toolchains in the store are linked into each session's own `RUSTUP_HOME`, so a toolchain the store lacks still installs there.
Without the store, sessions install their locked tools into their own volume.

It's off by default.
Turn it on with ReadWriteMany storage, since sessions on every node mount it.
Rook's CephFS class, `ceph-filesystem`, is one; a ReadWriteOnce class such as a plain block-storage one won't do:

```yaml
toolStore:
  enabled: true
  storageClass: ceph-filesystem   # Rook's CephFS class; empty for the cluster's default
  size: 50Gi
  cache:
    size: 20Gi                    # the installer's own download cache, on the same class
```

The chart then makes both claims and grants the runtime `get`, `list`, `create` and `delete` on Jobs and `get` on `pods/log` in its namespace, where it reads each installer's answer.
It also mounts the store's claim read-only in the runtime's pods.
The chart always holds the installer's pods (`app.kubernetes.io/component: sloppod-tool-installer`) to DNS and public addresses on ports 443 and 80, never the cluster or a private network: a session can name a GitLab or Forgejo project whose release links, or a packslip project whose signed resources, point anywhere.
They need GitHub, GitLab and Forgejo hosts for their tools, the tools' download hosts (e.g. `nodejs.org`, `static.rust-lang.org`) and mise's aqua registry.
A proxy or mirror on a private address needs a CiliumNetworkPolicy of your own that also selects those pods and allows it: Cilium adds up the policies that select a pod.
If the namespace has other default-deny policies, allow them that egress too.

## Kubernetes access (optional)

The `kube` grant ([ADR 2](adr/0002-capabilities.md) and [ADR 11](adr/0011-enforcement-at-the-pod-boundary.md), 2026-12-10) lets a session use the API server of the cluster sloppod runs in, through a listener of its own, with no token in its pod.
It's off by default, and on once the chart names namespaces a grant may reach, or offers cluster scope:

```yaml
kube:
  namespaces: [app-staging, app]   # or namespaceSelector: sloppod.dev/grantable=true
  cluster: false                   # whether a grant may be at cluster scope
  maxWriteHours: 8                 # the longest a grant that writes runs before its owner extends it
  maxStreamSeconds: 600            # the longest an exec, attach, port-forward, proxy, watch or followed log stays open (at least 1)
  levels: []                       # empty: the chart's read, write and admin
  extraRules: {read: [], write: [], admin: []}   # rules added to the chart's levels, e.g. for CRDs
```

A grant names a level and a scope: `read` on `app-staging` for 2 hours, say.
A session asks for one with `request_grant`, or its owner grants one from its grants list, which offers the levels and namespaces the chart allows.
Each level is a ClusterRole.
The chart ships three of its own, `<release>-kube-read`, `-write` and `-admin`, with `view`'s, `edit`'s and `admin`'s rules for Kubernetes' built-in API groups written out.
`read` leaves out Secrets, `exec` and proxying.
To grant rights to CRDs (Flux's, CNPG's, say), add rules to the chart's levels with `kube.extraRules`.
`read`'s go into all three levels, `write`'s into `write` and `admin`, and `admin`'s into `admin`:

```yaml
kube:
  extraRules:
    read:
      - apiGroups: [helm.toolkit.fluxcd.io, kustomize.toolkit.fluxcd.io, source.toolkit.fluxcd.io, postgresql.cnpg.io]
        resources: ["*"]
        verbs: [get, list, watch]
    write:
      - apiGroups: [helm.toolkit.fluxcd.io, kustomize.toolkit.fluxcd.io]
        resources: [helmreleases, kustomizations]
        verbs: [create, delete, patch, update]
```

They're written into the chart's ClusterRoles, so changing them suspends the live grants of the levels they change, as any edit to a level does (below).
A wildcard in `resources` covers whatever the group gains later, so name resources where a new one could matter, such as in a group that holds credentials.
Or list levels of your own, each a name and a ClusterRole you provision.
A list that isn't empty replaces the chart's levels, and the chart no longer makes their ClusterRoles, nor takes `kube.extraRules`:

```yaml
kube:
  levels:
    - {name: read, clusterRole: my-read}
    - {name: flux-reconcile, clusterRole: my-flux-reconcile}
```

A level can't be an aggregated ClusterRole (one with an `aggregationRule`), since its rules change whenever something installs: the runtime refuses one.
The runtime reads whether a level writes from its rules: any verb but `get`, `list` and `watch`, and any verb on `pods/exec`, `pods/attach`, `pods/portforward` or a `proxy` subresource.
A rule on every resource (`resources: ["*"]`) writes only where its groups include the core group, `"*"` or a group an aggregated API serves (an APIService with a `service`, such as `metrics.k8s.io`): a CRD's group has no subresource that acts on a workload.
So the runtime lists and watches APIServices, and an aggregated API appearing for a group a level's `*` rule names revokes the live grants of that level.
On upgrading to a release that judges `*` this way, a level whose `*` rule names an aggregated group already there gets a new hash, so its live grants are revoked once and asked for again.
Live grants of other levels stand as they were approved, with the bindings and expiry they had: a `read` level with `*` on CRD groups is bound cluster-wide only for grants approved after the upgrade.
It watches the levels' ClusterRoles, and editing or deleting one revokes the live grants of it, so the sessions that held them ask again; putting the old rules back doesn't restore them.
A level that writes, granted at cluster scope, is bound as a RoleBinding in each grantable namespace, never cluster-wide, so it can't be granted while none is listed or selected.

A grant that writes, or that crosses a sensitive namespace, is approved one at a time: no standing approval covers it, and a grant that writes must expire within `maxWriteHours`.
The sensitive namespaces are sloppod's own (the runtime's and the sessions'), the LiteLLM operator's (`litellm.namespaces`) and the ToolHive servers' (`toolhive.namespaces`).
A grant reaching one with rights that get around sloppod shows what they are, such as "can read sloppod's database password and master key" for Secrets in sloppod's namespace, and what a write there leaves behind once the grant ends.
Nothing is refused for where it points: `read` on sloppod's namespace, to troubleshoot it, carries no warning.

The chart gives the runtime:

- `get`, `list`, `watch` and `bind` on the levels' ClusterRoles, by name;
- create and delete on `rolebindings` in each listed namespace, or cluster-wide with a selector or cluster scope (with `list` and `watch` on namespaces for a selector), and on `clusterrolebindings` with cluster scope;
- create and delete on `serviceaccounts`, and create on `serviceaccounts/token`, in its own namespace, where each session with a grant gets a ServiceAccount, `sloppod-session-<id>`.

A ValidatingAdmissionPolicy (Kubernetes 1.30 or later) limits the bindings the runtime's ServiceAccount writes to the listed levels and the sessions' ServiceAccounts.
That keeps it to the list even if it's compromised.

While a session holds a live grant, Cilium redirects its connections to the API server (`kube-apiserver`, ports 443 and 6443) to its kube listener, and the authorizer allows a request only when one of its grants covers it, putting a short-lived token for its ServiceAccount in place of the placeholder its kubeconfig holds.
The listener's Envoy, Cilium's, connects on to where the session's connection was headed: after socket LB, a control-plane node's address on 6443.
The upstream still checks the API server's certificate against the cluster's CA and the name `kubernetes.default.svc`.
Revoking a grant, or its expiry, refuses the session's new requests under it at once, and cuts its access in order: the policy stops redirecting to the API server, the listener is deleted two seconds later, then the stale bindings go, and the policy redirects again to a new listener for the grants left.
Access through those grants pauses for the cut, and the authorizer refuses all of the session's requests meanwhile.
The listener written for the grants left has a name of its own (`sloppod-kube-<session>-<epoch>`, the epoch moving on with each cut).
If bringing a session's ServiceAccount and bindings in line fails (the API server refuses a deletion, say), the runtime logs a warning and applies the session's other egress without the redirect, so it has no API server until a try works.
It tries again 5 seconds later, waiting twice as long each time up to 5 minutes.
An `exec`, `attach`, port-forward, proxy, watch or followed log (`kubectl logs -f`) already open isn't ended by the cut: Envoy keeps the connections a listener accepted when the listener goes.
Each ends within `kube.maxStreamSeconds` (10 minutes by default) of when it opened, and opened again it's checked against the grants left; kubectl opens a watch again by itself.
The listener tells a stream by its path or its `watch` or `follow` parameter as sent, so the authorizer refuses a request whose query names a parameter percent-encoded, which the API server would decode.
Every session finds `~/.kube/config` written for it, with a placeholder token, and while it holds a grant, kubectl in mise's global config for `mise install`.
A sub-session never inherits its parent's grants of `kube`: it asks for its own.
Narrowing a grant isn't offered; revoke it and grant the narrower one.

Take scope away in stages.
A grant whose level now binds a different ClusterRole, or whose namespace is no longer listed (with `namespaces`) or matched (the runtime watches the selector's namespaces), or that is at cluster scope once `cluster` is off, stops counting at once and is revoked, and the authorizer refuses the session's requests until its bindings are gone.
The runtime deletes those bindings with the RBAC the chart gives it for that scope, so revoke the grants (or let them run out) and wait for their RoleBindings and ClusterRoleBindings (labelled `sloppod.dev/grant`) to go before you remove a namespace, turn `cluster` off, or turn `kube` off altogether.
With `kube` off, the runtime no longer touches RBAC: it logs a warning at startup if sessions still hold grants or bindings, and what's left (labelled `sloppod.dev/session`) is yours to delete.

## Namespaces of sessions' own (optional)

The `namespace` grant ([ADR 13](adr/0013-container-workloads.md), 2026-12-22) gives a session a namespace of its own, `sloppod-s-<session id>`, for workloads such as a throwaway Postgres, which it reaches with kubectl through the same listener as the `kube` grant (above), with no token in its pod.
It needs nothing of `kube.*`, and it's off by default:

```yaml
namespace:
  enabled: true
  quota:
    default: {cpu: "2", memory: 4Gi, storage: 10Gi, pods: 10}  # what a grant gets for each part it doesn't name
    max: {cpu: "8", memory: 16Gi, storage: 50Gi, pods: 50}      # the most a grant may ask for
  limitRange:                                                    # each container's defaults, where it sets none
    defaultRequest: {cpu: 100m, memory: 128Mi, ephemeral-storage: 256Mi}
    default: {cpu: 500m, memory: 512Mi, ephemeral-storage: 1Gi}
```

The grant carries the namespace's quota, which becomes its ResourceQuota: CPU and memory bound both requests and limits, storage bounds both its volume claims and its containers' own disks (`limits.ephemeral-storage`, so with the default 1Gi limit per container, `storage` also caps how many containers run), and `pods` its pods.
A grant within `quota.default` may be covered by a standing approval; one above it is approved one at a time.
The session asks for another quota with `request_grant`, and approving it changes the ResourceQuota in place.
The namespace enforces PodSecurity `restricted`, so its pods run as non-root with seccomp `RuntimeDefault`, all capabilities dropped and no privilege escalation (a plain `kubectl run`, or an image that must start as root, is refused), and has a CiliumNetworkPolicy that lets in only its own pods and the session's pod, and lets its pods reach only each other and cluster DNS for in-cluster names: nothing outside it, the API server included.
The session's level there, the chart's `<release>-namespace` ClusterRole, is `write`'s rules without NetworkPolicy or Ingress writes; it has no rights to quotas, LimitRanges or Cilium's policies.
An admission policy refuses any Service there that isn't a plain `ClusterIP` one without `externalIPs`, so nothing in it asks a load balancer or ingress controller for outside exposure.
Another refuses a pod whose probe or lifecycle hook names a `host`, which the node's kubelet would send past the namespace's policy.
Recent Kubernetes releases' PodSecurity refuses those too; the policy holds them on releases whose PodSecurity doesn't.
The namespace goes when the grant does (revoked or run out), when the session is archived or, after a deletion, purged; parking keeps it, with whatever runs in it.

Making namespaces is cluster-wide, so the chart gives the runtime create, get, patch and delete on `namespaces`, writes to `resourcequotas`, `limitranges`, `ciliumnetworkpolicies` and `rolebindings` in any namespace, and `bind` on the namespace level's ClusterRole.
A ValidatingAdmissionPolicy (Kubernetes 1.30 or later) keeps those writes to namespaces named `sloppod-s-*` that carry the label `sloppod.dev/session`, and the namespace level's bindings to them.
Another keeps the RoleBindings the runtime makes or deletes to its levels and sessions' ServiceAccounts, and keeps `kube` levels out of `sloppod-s-*` namespaces: with this on, a listed or selected namespace named like that is never granted as `kube`.
A session archived and woken again gets its namespace back empty, once the old one has gone.
Before turning it off, revoke the sessions' `namespace` grants and wait for their namespaces to go: off, the runtime no longer touches them, and what's left (labelled `sloppod.dev/session`) is yours to delete.

## Work graphs' Inbox

Every few minutes, and as GitHub's `issues` deliveries tell of a change, the runtime sweeps the repositories each work graph's items link issues or pull requests of, as the owner's GitHub App ([#611](https://github.com/bo0tzz/sloppod/issues/611), [ADR 30](adr/0030-work-items.md)).
An open issue no item links, in any state, gets an item in the graph's Inbox, for triage; pull requests are never swept.
Issues with a label listed under `work.skipLabels` are left alone; the list is empty by default.
Labels compare without case.
For example, to leave out what won't be done, and Renovate's Dependency Dashboard once its `dependencyDashboardLabels` gives it a label such as `dependency-dashboard`:

```yaml
work:
  skipLabels: [wontfix, dependency-dashboard]
```

## What a session keeps

What each session holds in the cluster, by its phase ([ADR 25](adr/0025-session-lifecycle.md), #455):

- **Running** (starting, idle, working, waiting): its Sandbox and pod, its workspace volume, its CiliumNetworkPolicy and CiliumEnvoyConfig listener, and its keys.
- **Parked:** its Sandbox (suspended) and volume.
  A session idle for `session.parkAfter` (default `4h`, `off` to turn it off) is parked by itself, a work session with nothing at stake (its last checkout report shows its work all pushed, no pull request open, nothing in review or waiting on the user) sooner, after `session.parkClearAfter` (default `30m`, `off` to leave it to `session.parkAfter`), and one waiting on a time or an event (`wait_for`, #72) once it has been quiet for a minute; a wait's timer is at least `session.waits.minimum` (default `10m`) and at most `session.waits.maximum` (`30d`) away, and `session.waits.default` (`7d`) when the agent gives none.
  A wait's check, a wasm module the runtime runs, is bounded by `session.waits.checks` (how often it may run, and the time, memory, requests and answer size of a run, and how many run at once; docs/api.md has the details): agent-written code runs in the runtime, so its requests go only through the session's egress decision.
  The policy fences the pod in while it stops (nothing but the link to the runtime it has open, so its supervisor's last report arrives) and is removed once the pod is gone; waking applies it again, and mints its keys if they're gone.
- **Archived:** nothing in the cluster: its Sandbox, volume, policy, listener and keys are removed.
  A session parked and quiet for `session.archiveAfter` (default `14d`, `off` to turn it off) is archived by itself unless it's pinned, its last report shows work not pushed, it has a wait open (its quiet counts from when its last wait ended), or it has an `ask_user` question open.
  A release before #1013 doesn't hold a session with a question open, which only the idle sweep of a later release parks: while one runs, during a roll or after a rollback, it archives such a session once its quiet (counted from its last activity, not from parking) reaches `session.archiveAfter`, if its last report shows its checkouts all pushed; set `session.archiveAfter` to `off` for a rollback past #1013 that may last.
  One that has no report from as its pod last stopped (parked before archiving was built) is woken once, one at a time and without a model turn, and parked again to take that report.
  The runtime logs each session it holds back, once per reason while that lasts, as `a parked session is held back from archiving` with `session` and `reason`: `no_final_report` once its pod is gone and it has had its one check (with `missing`: `never reported`, `incomplete` or `not final`; a warning goes with it, since it waits then for a fresh final report, from being woken and stopping again, or for its owner to archive it), `unpushed_work` (with the `checkouts` that have it), `open_wait`, `question` (an `ask_user` question open), or `held_after_autopilot_run` (ADR 32: held, it isn't checked).
  A runtime that restarts, or a replica that takes the checks over, logs them again once.
  The owner archives one by hand from its menu.
  Resuming it places it afresh: a new volume, its repository cloned at its session branch, its keys minted again.
- **Stopped** (it can't start again): its pod is ended, fenced in while it goes, and then its policy, listener and keys go.
  Its volume, with the suspended Sandbox that owns it, goes a week after it stopped, unless the user keeps it (Settings → Storage).
- **Deleted:** everything stays, parked, for the 7 days it can be restored, then goes.
  A review session that's done goes at once.

In every phase the transcript, proposals and branch stay: the searchable history and proposals live in the database, the agent's raw transcript files in the database and the bucket (a tail in Postgres, the rest moved onto the bucket), and branches on GitHub.
Every 5 minutes the runtime also sets each session's pod and egress right against the database: an active session missing its Sandbox or its policy and listener gets them back, and a parked or stopped one whose pod runs again is suspended (logged as `putting back an active session's pod`, `putting back an active session's egress` and `suspending the pod of a session that's parked or stopped`).
An hourly sweep removes Sandboxes, volume claims, policies and listeners whose session the database knows and has purged, such as ones whose removal failed, and logs each (`removed the objects of a purged session`).
Objects of sessions the database doesn't know at all are left alone: started against an empty or restored database, a wrong `sloppod-db` Secret, or one shared with another install in the namespace, every session would look unknown, and removing them would lose their work.
The sweep logs them instead, once an hour with a count and the ids (`objects of sessions the database doesn't know; left alone`).
If they really are leftovers, remove them by hand: `kubectl delete sandbox sloppod-<id>`, `kubectl delete pvc workdir-sloppod-<id>`, `kubectl delete ciliumnetworkpolicy sloppod-session-<id>` and `kubectl delete ciliumenvoyconfig sloppod-egress-<id>`.
Each session's supervisor reports its volume's use every 5 minutes and once more as its pod stops, so a parked session shows what it keeps; the session list, a session's header and Settings → Storage show it.
Settings → Storage lists every volume the cluster holds for the user's sessions (`GET /storage`, from the placement backend's claims): reviewers' and deleted ones' too, one never measured (parked before sessions reported) as "not measured", and, in a group of their own, those of sessions the database doesn't know.
Its count of volumes is that of `kubectl get pvc` for `workdir-sloppod-*` claims, for one user.

A session's volume also grows before it fills up (#479).
When a report says 85% of it is used, the runtime patches the claim to half again more, at least 5Gi, up to `session.storage.maxSize` (default `100Gi`).
More room is only asked for once the cluster has given what it last asked for: while the claim asks for more than it has, or a resize condition stands (`Resizing`, `FileSystemResizePending`), the report is left for the next one.
The session is told when its volume grew.
Where it can't grow any more — the storage class doesn't allow expansion, so the cluster refuses the patch, or the volume is at `maxSize` — the session is told once that its workspace is full and to clean build output or caches, not at every report; a workspace that's cleaned up below the threshold and fills up again is told again.
While the cluster still owes the room it was asked for, the size the claim asks for isn't room the session can use yet, so what the pod's own filesystem reports is measured instead: one that's all but full is told once to clean up rather than left waiting for room that may need a new pod.
A session that isn't acting — parked, stopped or deleted — is told in its transcript rather than through its agent, since a notice kept for an absent agent wakes the session when the queues are restored; one still full when it runs again is told then.
The runtime needs `get`, `list`, `delete` and `patch` on `persistentvolumeclaims`, which the chart grants.

A session pod's **memory** grows and shrinks in place ([ADR 39](adr/0039-session-memory-grows-in-place.md)), request and limit together.
Its supervisor reads the pod's memory cgroup every second and reports it over its link, at once when use crosses `SLOPPOD_SESSION_MEMORY_GROW_AT` (0.7) of the limit or memory pressure (`some avg10`) crosses 10%; the replica the link is on, the session's owner, resizes it.
Use is what the kernel can't reclaim (`memory.current` less page cache, tmpfs counted back in), so a build's page cache doesn't grow a pod.
At 70% of the limit, or under pressure, the runtime patches the pod's `resize` subresource to the next size that puts use back under 70%, a step at a time, up to `session.memory`, and asks nothing more until the kubelet has applied it.
Once the session has been idle for 10 minutes (no turn, nothing queued, none of its commands running), it shrinks to the smallest step that puts use under half, never below the floor, and only when `memory.current`, page cache included, is 256 MiB under that: the kubelet won't shrink a container below what it holds, so a pod that built stays at its size until it's parked or replaced, and starts at the floor again.
The agent can also ask ahead of heavy work it knows of, such as a clean release build, with `request_memory` (up to `session.memory`, rounded up to a step); the session prompt tells it to.
When the node has no room for a growth (`PodResizePending`, `Deferred` or `Infeasible`, or the API server refusing a size above the node's allocatable memory), the agent is told once to carry on with less, and offered a **move**: calling `request_memory` with the size takes it up, as does asking for a size the node can't fit.
The kubelet retries a `Deferred` growth by itself, and the agent hears if it goes through.
A loop's growth that hasn't gone through by the time the session has been idle for a minute is withdrawn, back to the size the pod has, so it doesn't hold room on the node; one the agent is moving for isn't.
A move waits until the session is quiet and settled (no turn, nothing queued, its supervisor's report from after the last turn saying none of the agent's commands run), so a running build is never cut off; then the runtime records the pod's UID, writes the larger size into the session's Sandbox and deletes that pod gracefully (only that one, by its UID), as an image roll does, and the scheduler places the new one where there's room.
The agent carries on its conversation there, with its commands ended and no page cache.
Once the moved pod is on a node, the floor is written back into the Sandbox, so the session's next pod starts small again; a growth that goes through in place before the move happens makes it moot.
A moved pod that waits for room makes quiet sessions park as any pod short of room does; once it has waited 5 minutes with no park still under way and no quiet session left to park, or 15 minutes whatever is left (a session that looks quiet may still refuse a park, e.g. while a background task of its agent's runs), the move is given up: the pod is replaced again at the size it had (deleted only if it's still unscheduled, by its resourceVersion), and the agent is told.
Moves are kept in the database (`memory_moves`), so whichever replica owns the session carries one on after a handover: it tells the old pod from the new one by UID, keeps the move's size when it places the session meanwhile, and moves the old pod again at a quiet moment if it's still there 30 seconds after the move began.
A move is offered only where the session's workspace volume can follow its pod to another node: not for a volume tied to one (`local`, or a node affinity naming a node, as local-path's does), where a move would bring the pod back to the same node.
Storage that attaches on any node (network block storage, Ceph RBD), or on any node in a zone, is what moves need.
The runtime needs `patch` on `pods/resize`, and `get` on `persistentvolumes` (a ClusterRole) to tell whether a volume is tied to a node, which the chart grants.
Only a supervisor that says it reports its memory is given the thresholds, and only its pod is resized: one from before ADR 39 keeps the size it was placed with, the floor.
Resizing needs Kubernetes with in-place pod resize (generally available from 1.35), nodes on cgroup v2 (the supervisor reads its container's `memory.current`, `memory.stat` and `memory.events`; without them it reports nothing), and a session image as new as the runtime.
Where any of these is missing, pods placed at the floor never grow: set `session.memoryFloor` to `session.memory` before upgrading, which places every pod at that fixed size, as before.

A sub-session's workspace can start as a **copy** of its parent's volume ([#478](https://github.com/bo0tzz/sloppod/issues/478)).
`spawn_session`'s `workspace: "copy"` has the child's claim cloned from the parent's (`dataSource: {kind: PersistentVolumeClaim, name: workdir-sloppod-<parent>}`, which the storage class has to support: `CloneVolume` on a CSI driver), at least as big as the one it copies; `"fresh"` gives it a volume of its own.
It's the default for a child working on the parent's repository and fresh for one working elsewhere, and the parent's answer says which the child got — including when a copy it asked for couldn't be made, which is where a storage class with no clone support shows.
The child gets the parent's checkout, tools, dependencies and caches, and nothing of the parent's identity or work: before its agent starts, its supervisor puts the checkout on the child's own branch from the parent's pushed head, without the parent's uncommitted, untracked or stashed changes, and clears what the parent left of its agent state, transcripts and keys.
The clone is of what's on the parent's disk, so the runtime has a running parent's pod flush its workspace (`sync -f`) first; a copy that's still missing objects (the remote-tracking refs of a fetch that hadn't reached the disk) has those refs dropped and fetched again, or is cloned afresh if more is missing, and the child is told which ([#512](https://github.com/bo0tzz/sloppod/issues/512)).
A clone that never provisions — the storage class refuses it, or it keeps failing — is replaced by a fresh volume a couple of minutes in, and the child is told; Settings → Storage shows the claim either way.
A Sandbox keeps the volume claim template it was created with, which the cluster won't change: placing the session again (a wake, a restart) leaves it as it is, though the copy has since been taken over or the parent's volume has grown.

## Semantic search (optional)

`sessions_search` matches text: stems, phrases, identifiers and typos.
Give it an OpenAI-compatible embeddings endpoint and it also finds related wording, so a search for "authentication" finds a message about logging in (`docs/api.md` has how).
One endpoint serves the whole install, set in the chart's values rather than per user, since vectors from different models can't be compared.
Reuse the one memini runs on ([ADR 8](adr/0008-shared-memory-service.md)) if you have it:

```yaml
embeddings:
  url: http://litellm.ai.svc:4000/v1   # the API's base: requests go to {url}/embeddings
  model: text-embedding-3-small
  dimensions: 1536                    # the size of the model's vectors
  keySecret:                          # leave name empty for an endpoint without a key
    name: sloppod-embeddings
    key: api-key
```

- **It needs pgvector in the database.**
  The runtime creates the `vector` extension at startup (`create extension if not exists vector`) and a table of vectors next to the search index; neither is a migration, so a database without it runs fine and search stays text-only, which the runtime logs once (`semantic search is off`).
  VectorChord provides pgvector's `vector` type, so a Postgres set up for memini has it; stock `postgres` images don't, `pgvector/pgvector`'s do, and CloudNativePG's vary by flavour: check with `select * from pg_available_extensions where name = 'vector';`.
  pgvector isn't a trusted extension, so unless the runtime's user is a superuser, an admin runs `create extension vector;` in the database first.
  pgvector 0.8 or later is best: its iterative index scans keep a filtered search (`since`, `role`, a tag) from coming back short.
- **The messages go to the endpoint.**
  A background worker sends the first 2,000 characters of every user and agent message in every history to it, and search sends each query.
  That's whatever came up in sessions, private repositories included, so use an endpoint you'd trust with them: one you run yourself, or a provider you already send that content to.
  The runtime needs egress to it if its namespace restricts that.
- **Catching up.**
  After it's turned on, the worker embeds existing histories newest first, 32 messages a request with a short pause between, and retries with backoff when the endpoint fails (a message it refuses outright, with a 400, 413 or 422, is tried shortened, then left out); nothing waits on it, and a search says how many of the sessions searched aren't embedded yet.
  Changing the model or the dimensions embeds everything again.
- **Work items too.**
  Once semantic search is on, the runtime also embeds the title and the start of the description of the work items in graphs it estimates costs for (ADR 37), and again when they change or the model or its dimensions do.
  Up to 256 texts are embedded a minute, one replica at a time, counted from those kept; a call the endpoint refuses is made again a text at a time, and its texts don't count.
  A text the endpoint rejects as input (400, 413, 422) is left out until it changes, or for a day.
  A model's estimate of an item then gets the finished items closest to it in meaning as its anchors, rather than those sharing its words.

## Telemetry

Sessions' agents can export their own OpenTelemetry ([#487](https://github.com/bo0tzz/sloppod/issues/487)): Claude Code's metrics (`claude_code.token.usage`, `cost.usage`, `active_time.total` and others), its events as logs (`api_request`, `tool_result` and others) and, in its beta, traces; Codex's metrics only, since its log events (`codex.tool_result`) carry tool arguments and output whatever its settings say, and its spans may too.
Of Codex's metrics the runtime passes on only those about its turns, model requests and tool and MCP calls (`codex.turn.token_usage`, `codex.api_request`, `codex.tool.call` and a few more), and of its histograms only their sums, counts and an `le="+Inf"` bucket holding the count: it exports some 170 more about its own workings, mostly histograms with many buckets, which came to 12,000 series a review session.
Give the chart an OTLP/HTTP URL for each signal to collect, e.g. the Victoria stack's, each of which takes OTLP directly:

```yaml
telemetry:
  otlp:
    metrics: http://victoria-metrics.monitoring.svc:8428/opentelemetry/v1/metrics
    logs: http://victoria-logs.monitoring.svc:9428/insert/opentelemetry/v1/logs
    traces: http://victoria-traces.monitoring.svc:10428/insert/opentelemetry/v1/traces
```

A signal left empty isn't collected, and with none set the agents export nothing.
Agents send to their supervisor's local proxy, which passes it to the runtime's sessions port (`/otlp/v1/<signal>`), and the runtime forwards it to these URLs, so only the runtime pod has to reach them; a session's egress doesn't change.
The session image has to be one from this release or later for its supervisor to serve `/otlp`; older pods export into a `404` until they move onto the new image.

Everything a session exports carries resource attributes naming it: `sloppod.session.id`, `.owner`, `.kind` (`work`, `sub-session`, `review` or `utility`), `.parent` for a sub-session, `sloppod.agent`, `sloppod.model` when the session names one, and `sloppod.work_items`, the work items linked to it, separated by `|`; its metrics also carry `sloppod.credential.id`, the usage-limited account it spends now, unless it's on an endpoint, and each point of a counter or histogram carries `sloppod.temporality`, `delta` or `cumulative`, as the agent sent it.
It also names the version of what sloppod told it ([#564](https://github.com/bo0tzz/sloppod/issues/564)): `sloppod.prompt.session` and `sloppod.prompt.tools`, a 12-digit hash each of the session prompt and of the tools' descriptions and schemas, and `sloppod.version`, the runtime's, when it was released with one.
Each hash is taken of its text rendered for fixed stand-in values, not of the session's own, so all sessions on one build share it, and it changes only when its own text does: outcomes grouped by it compare a change to one text without mixing in another made in the same release.
The runtime stamps these attributes on each export as it forwards it, replacing whatever the agent said (any `sloppod.*` attribute, at any level and also as a key/value list that a store flattens to one, and `service.namespace`), drops metrics named `sloppod.*`, and gives an export whose `service.name` is `sloppod-runtime` the agent's name instead, so a session's data can't pass for another session's or the runtime's.
That needs OTLP/HTTP's protobuf encoding, uncompressed, which is how the agents are set up; anything else gets `415`.
Prompts, responses and tool input aren't exported: Claude Code's `OTEL_LOG_*` content switches stay at their defaults, which are off, and Codex exports neither logs nor traces.

The runtime exports metrics of its own to the same `metrics` URL, as `service.name` `sloppod-runtime`, every minute.
Each account with usage limits (a Claude account, a ChatGPT login) whose quota has been reported has, with `sloppod.credential.id`, `.kind` and `.owner` as attributes:

- `sloppod.quota.utilization`: how much of each window it has used, from 0 to 1, by `sloppod.quota.window` (`five_hour`, `seven_day`, or whatever else its provider reports), as its provider last said;
- `sloppod.quota.resets_at`: when each window starts over, in seconds since the epoch;
- `sloppod.quota.started_at`: when each window started, in seconds since the epoch: its reset less its length, unless the runtime saw it start over before its reset (`docs/api.md`, Quotas);
- `sloppod.quota.limited`: `1` while its provider refuses it, `0` otherwise;
- `sloppod.quota.sessions_in_turn`: how many sessions are in a turn on it;
- `sloppod.autopilot.slots_taken`: while an autopilot run goes on it, how many sessions hold the run's slots.
While a run on it is paced (`docs/api.md`, Pacing), each also has, with `sloppod.credential.id`, `.owner` and `sloppod.autopilot.run.id`, what the run's last pass decided by, as the run's `pace` shows it: `sloppod.autopilot.rate` (five-hour utilization per hour per session), `.others` (per hour, the account's other use as projected over the window, when the rate is by spend), `.target` (sessions the window has room for) and `.need` (utilization a session takes to see it through), and the account's fit as the pass went by it, once fitted: `sloppod.autopilot.fit.per_dollar` (five-hour utilization per dollar its sessions spend) and `.fit.baseline` (per hour, its use outside sloppod).
They plot next to `sloppod.quota.utilization` and `.slots_taken`; the event below has what they were worked out from.

They come from the same usage reports the usage meters show (Claude Code's in its sessions, ChatGPT's usage endpoint every 5 minutes), read again every 30 seconds; the runtime keeps no history of them, VictoriaMetrics does.
Graph autopilot ([#543](https://github.com/bo0tzz/sloppod/issues/543)) reads them back to pace itself, with what each session spent by Claude Code's `claude_code.cost.usage` (`claude_code_cost_usage_USD_total` in Prometheus' naming), through `telemetry.metricsQuery`, a Prometheus-compatible query API such as VictoriaMetrics' own (`http://victoria-metrics.monitoring.svc:8428`).
A run on a Claude account can't start without one, and starts nothing new while it fails (`docs/api.md`, Autopilot).
It also reads a week of them to estimate what a run it suggests before an account's weekly reset could spend; without a query API it suggests none.
Work items' costs and estimates ([ADR 37](adr/0037-cost-estimates.md)) come from the same counter: the runtime reads what each session linked to an item spent once it has gone quiet, a few sessions a minute, and keeps it, so it no longer depends on the store's retention; without a query API there are none.
After the upgrade to the release that leaves endpoint models out, the runtime reads every session again from its start, a few a minute, into a table of its own (`session_costs`; the release before keeps `session_spend`, so a rollback and its return don't mix the two): until its sessions are read, an item shows no cost, and a session whose start the store no longer has leaves its items uncosted.
After the upgrade to the release that prices endpoint models from their tokens, the runtime reads the tokens of each session that was on one from its start, a few a minute (`session_tokens`); until then, and for a session whose start the store no longer has, its items show no cost.
A session that started before the store's earliest data, or within 30 minutes of it, leaves its items without a cost.
The runtime reads the gauges back by name either as exported (`sloppod.quota.utilization`, label `sloppod.credential.id`) or as converted to Prometheus' naming (`sloppod_quota_utilization_ratio`, `sloppod_credential_id`, as VictoriaMetrics' `-opentelemetry.usePrometheusNaming` has it), so either setting works.

Each endpoint model with a price has `sloppod.endpoint.price`, in dollars per token, by `sloppod.model` (the model's id, `endpoint:<location>:<model>`, as sessions' telemetry has it) and `type` (`input`, `output`, `cacheRead`, `cacheCreation`, as Claude Code's `claude_code.token.usage` labels them), so a query multiplies one by the other.
It's what the endpoint publishes (LiteLLM's model info), read every 5 minutes with the key of a session on the model, and when a session is placed on a model with no price yet or its key is released, with the input price for a cache price the model doesn't have; a model with no input or output price has none.

What the runtime keeps of sessions has gauges too, read again from the database every 5 minutes, so how much storage sessions hold, and why parked ones aren't archived (ADR 25), can be answered from the metrics store without its database.
Each counts the sessions whose volume is still there (not archived, removed or purged), by `sloppod.session.phase` and `sloppod.session.hold`:

- `sloppod.sessions`: how many there are;
- `sloppod.sessions.disk_size` and `.disk_used`: their volumes' provisioned and used bytes, as their last disk reports said;
- `sloppod.sessions.disk_reported`: how many of them have a disk report, which the bytes above leave out otherwise.

The hold is `none` for a session that isn't parked, `deleted` for a deleted one its purge hasn't removed yet, and `archiving` for a parked one whose archiving began or was asked for.
For any other parked one it's the first of what holds it from being archived by time: `pinned`; no final checkout report, as `never_reported`, `incomplete` (one that couldn't read every checkout) or `not_final` (not taken as its pod stopped); `unpushed` work; `waiting` on an open wait; `question`, an `ask_user` question open, whose answer wakes it; `quiet`, not quiet for `session.archiveAfter` yet (or archiving by time is off); or `due`, which the next sweep archives.
The conditions are the ones archiving decides by, so `due` is what it would take now.
A group with no sessions has no series.

Each replica of the runtime ([ADR 38](adr/0038-several-runtime-replicas.md)) also has, with `sloppod.runtime.replica`, the id it registered under in `runtime_replicas` (new each time a process starts), what it holds:

- `sloppod.runtime.hub_sessions`: how many sessions its hub keeps live state for.
  A session's entry is dropped once, for 5 minutes, it has no supervisor link and no UI following it and nothing queued or held for it (and, if its agent was told its container ended, once that end is more than 10 minutes old, so it isn't told twice), so this follows the sessions in use rather than growing until a restart;
- `sloppod.runtime.links`: how many supervisor links are open to it;
- `sloppod.runtime.acp_connections`: how many UI connections (`/acp`) are open to it;
- `sloppod.runtime.mcp_streams`: how many sessions' `/mcp` streams of tool changes are open to it;
- `sloppod.runtime.pod_streams`: how many streams from session pods to their ports and files (ADR 34) are open to it;
- `sloppod.authz.decisions`: a counter of the requests its egress authorizer has decided since it started, by `sloppod.authz.decision` (`allow` or `deny`). It reports zeros too, so a replica whose authorizer Envoy can't reach shows as a series that stops rising.
- `sloppod.session.memory.*`: each linked session pod's memory ([ADR 39](adr/0039-session-memory-grows-in-place.md)), by `sloppod.session.id` rather than the replica, as its supervisor last read it from the pod's cgroup.
  From when the agent is launched or attached (not while the pod is prepared), the supervisor reads it every second and reports it when use moves by 64 MiB, its limit changes, or a new `oom` or `oom_kill` shows, and at least every 30 seconds; a pod not heard from for 90 seconds, or no longer linked to the replica, has no series there.
  In bytes: `.limit` (`memory.max`, none while there's no limit), `.current` (`memory.current`, page cache included), `.used` (what the kernel can't reclaim, `memory.current` less `file` plus `shmem`, what resizing goes by) and `.stat` by `sloppod.memory.stat` (`anon`, `file`, `shmem`, `kernel`).
  `.pressure` is `memory.pressure`'s `avg10` in percent, by `sloppod.memory.pressure` (`some`, `full`), where the kernel has PSI.
  `.events` is `memory.events`' counts since the pod's container started, by `sloppod.memory.event` (`max`, reclaim at the limit, which every build causes; `oom`; `oom_kill`);
- `sloppod.egress.last_seen_at` and `sloppod.turns.last_started_at`: when it last saw a session's request out (one its authorizer decided, or one to an endpoint model through `/inference`), and when it last started a turn (including one that failed within seconds), in seconds since the epoch, `0` if never.

Sessions' egress through their listeners ([ADR 11](adr/0011-enforcement-at-the-pod-boundary.md)) has, with `sloppod.egress.decision` (`allow`, `deny`, or `error` for a refusal that's the runtime's own, a query or a request policy failing), `sloppod.egress.decided_by` (what decided it: the request policy's name, such as `github`, `model-anthropic`, `model-codex`, `model-endpoint` or `memory-memini`; `link` for a link the user sent; `no_grant` or `no_policy` for a host the session reaches by neither; `session` for a session that can't act or wasn't named) and the session's `sloppod.session.owner` and `.kind` when it's known, and no hosts or paths:

- `sloppod.authz.duration`: how long the authorizer took to decide each request, in seconds;
- `sloppod.egress.request.duration`: each request's time, in seconds, from the listeners' access log, by `sloppod.egress.phase`: `total`, `before_upstream` (from the request to its first byte sent upstream: the authorizer, a new upstream connection and Envoy) and `upstream` (from that byte to the upstream's first byte back);
- `sloppod.egress.request.bytes`: each request's headers and body, by `sloppod.egress.direction`, `sent` or `received`.

The last two also carry `sloppod.egress.status` (the response's class, `2xx` to `5xx`, or `none`) and `sloppod.egress.upstream_connection` (`new`, `reused`, or `none` for a request refused before it went out).
All three also carry `sloppod.runtime.replica`, as each replica records its own; the dashboards sum them after `rate` or `increase`.
`sloppod.authz.duration` counts the checks the authorizer finished: one Envoy gave up on (its 10-second deadline) or couldn't send isn't in it, but its request is in `sloppod.egress.request.duration` as `error` (or `deny`) by `unknown`.
Together they split a slow request into the authorizer, the upstream and the rest.
Each listener sends its access log to the runtime's authorizer port (`envoy.service.accesslog.v3`), through the same cluster as `ext_authz`, and the authorizer stamps its decision on the request as `ext_authz` dynamic metadata, which the entry carries back; a request the authorizer never answered is `deny` or `error` by `unknown`.
Envoy doesn't say whether a request's upstream connection was new, so the runtime tells by the connection's local and remote addresses, which it remembers for each of the log's streams (one per Envoy worker, as are its connections) and takes as new again after an hour unseen, Envoy's idle timeout: a connection closed and another opened on the same pair of addresses within the hour counts as reused, and after the runtime restarts, the first request on each connection still open counts as new.
Each entry is also logged at `debug`, as `an egress request` with its labels and total seconds.
A session's listener gets the access log when its egress is next applied: at its start or wake, or when its grants or links change.

The runtime also records what only it knows, as it happens: an OTel log event to the `logs` URL, carrying the attributes of the session it's about (the same `sloppod.*` keys as above), and a count in `sloppod.events` to the `metrics` URL, by `event.name`, the session's owner, kind, agent and model, and the event's own attributes with few values.
Events about the turn-end judge (`sloppod.turn_end.*`) carry `sloppod.prompt.judge`, the hash of its prompts and model, and those about reviews (`sloppod.proposal.reviewed`, `sloppod.sub_session.reported`) `sloppod.prompt.review`, of the reviewer's instructions and round prompts, both counted too.
The judge's misfire rate under a version of its prompt is the share of its nudges answered by `nothing_started`.
Those that end something that took a while also record it in `sloppod.event.duration` (seconds), and as `sloppod.event.seconds` on the event:

| Event | Attributes |
| --- | --- |
| `sloppod.turn_end.judged`: a work session's turn-end judgement ([ADR 26](adr/0026-runtime-inference.md)) | `sloppod.judgement.verdict` (`ok`, `nothing_running`, or `failed` when the judgement failed), `.nudged` (whether a notice went out) |
| `sloppod.turn_end.answered`: the turn that answered such a notice | `sloppod.judgement.answer`: `started` if it left commands running, else `nothing_started` |
| `sloppod.turn_end.proposals_reminded`: a work session reminded at a turn's end to check that its proposals waiting for a decision still stand (docs/api.md, "Proposals that may be stale") | `sloppod.reminder.because` (`pushed`, `proposed`), `.proposals` (how many it named) |
| `sloppod.proposal.made` | `sloppod.proposal.kind`, `.reviewed`, `.id` |
| `sloppod.proposal.reviewed`: a review round's verdict | `sloppod.review.verdict` (`pass`, `changes`, or `stalled` for a round given up on), `.round`, `.findings.p0`, `.p1`, `.p2` |
| `sloppod.proposal.decided` (took: from the proposal) | `sloppod.proposal.decision` (`approved`, `rejected`), `.decided_by` (`user`, `standing_approval`, or `sloppod` for what isn't outward) |
| `sloppod.proposal.carried_out` | `sloppod.proposal.outcome` (`executed`, `failed`) |
| `sloppod.pull_request.checks`: a pull request's checks settled | `sloppod.checks.result` (`passed`, `failed`, or `flaky` for passing on the commit they failed on), `sloppod.repo` |
| `sloppod.pull_request.merged`, `.closed` (took: from the proposal that opened it) | `sloppod.repo`, `sloppod.pull_request.number` |
| `sloppod.sub_session.reported`: a sub-session's report carried out (took: from its start) | `sloppod.review.verdict` (`none` if unreviewed), `.rounds`, `sloppod.report.has_commits` |
| `sloppod.session.parked` | `sloppod.park.why` (`user`, `make_room`, `pull_requests_landed`, `finished`, `news_dealt_with`, `idle`, `idle_clear`, `waiting`, `sub_session_finished`, …) |
| `sloppod.session.woken` | `sloppod.wake.why`, `.news` |
| `sloppod.session.start`: a session's start or wake ended (took: from when it was asked for), whether or not the deployment collects traces, where the `sloppod.session.start` span has the same attributes | `sloppod.start.kind` (`new`, `wake`), `sloppod.wake.why` (`started` for a new one), `sloppod.start.end` (`turn` as its first turn was sent, `ready` with nothing to run, `failed`, `parked` or `stopped` before either, `placed_again` by another start) |
| `sloppod.session.start_failed`: starting or waking a session failed, each time, retries too; also counted by session in `sloppod.session.start_failures`, an instrument of its own so its many series stay out of `sloppod.events`'s (a session that keeps failing to start stands out from many failing once) | `sloppod.start.failed_at` (`runtime`: the runtime's part failed before the pod came up, which ends the start: what it was asked with, such as a work item another session claimed first, waking it from the archive, or placing its pod; in the pod, where it's tried again: `supervisor` preparing the pod or spawning the agent, `launch` what to launch, `agent` the agent's session) |
| `sloppod.turn.ended`: a turn ended, as its `sloppod.turn` span says | `sloppod.turn.end` (`ended`, `cancelled`, `limited`, `failed`, `force_settled`, `disconnected` when the agent's link dropped under it, `unsent`); a turn still running when the runtime stops isn't counted |
| `sloppod.session.wait`: a session's wait (#72) set or ended, or a run of its check | `sloppod.wait.what` (`set`; how it ended: `time`, `event`, `check`, `check_failed` after three failed runs, `stopped` by the agent, `ended` by the user, `archived`; or a run: `check_ran`, `check_failed_run`) |
| `sloppod.session.restarted` | `sloppod.restart.what` (`agent`, `pod`), `.why` (`mcp_servers`, `agent_exited`, `image`, `memory`: moved to a node with room for its memory (ADR 39), `user`: its owner asked for the agent to restart mid-turn, recorded as the request goes to the supervisor) |
| `sloppod.session.unschedulable`: a pod the cluster can't place, once it's said so | `sloppod.room.short_of` (the resources, empty when it waits for something else), `.reason` |
| `sloppod.session.volume_grown` | `sloppod.volume.from`, `.to` (bytes) |
| `sloppod.session.memory_resized`: a resize of a session pod's memory (ADR 39), as asked and as the kubelet answers it | `sloppod.memory.direction` (`grow`, `shrink`, `withdraw`: a growth the node couldn't fit, given up as the session went idle; `move`: the pod replaced on a node with room), `sloppod.memory.outcome` (`asked`; `done`; `deferred`: no room on the node now, the kubelet retries; `infeasible`: the node can never fit it; `error`: applying it failed, the kubelet retries; `refused`: the API server refused the ask for another reason, such as RBAC; for a move, `moot`: the pod grew in place first, or ended; `short`: the pod after it came up smaller than the move asked; and `given_up`: the moved pod found no room in 5 minutes with nothing left to park, or in 15 minutes whatever was left), and on the event only `.from`, `.to` (bytes) |
| `sloppod.session.out_of_memory`: a session's pod ran out of memory (ADR 39), as its supervisor's reading shows a new count in `memory.events` (not one before the first reading on the pod's current link: the event is best-effort, and the `.events` gauge has the counts), or as the kubelet reports its container `OOMKilled` to an agent starting in it within 10 minutes (one that never starts again isn't recorded; kube-state-metrics' termination reasons show the ones it observed) | `sloppod.memory.kind` (`oom`: it hit its limit with nothing left to reclaim; `oom_kill`: the kernel killed a process for it; `container`: the whole container was killed, with the supervisor in it), and on the event only `.count` (how many since the reading before; 1 for `container`) |
| `sloppod.quota.fell_back`: a session moved to another account because its own hit the usage limit | `sloppod.credential.kind`, `.from`, `.to` (the accounts' ids) |
| `sloppod.quota.reset`: one of an account's quota windows started over, about the account rather than a session | `sloppod.credential.id`, `.kind`, `.owner`, `.name`, `sloppod.quota.window` (`five_hour`, `seven_day`, …), `sloppod.quota.why` (`due` when its reset passed, `early` when a report showed its use fall before that) |
| `sloppod.quota.limited`, `.unlimited`: the provider started or stopped refusing an account, about the account rather than a session | `sloppod.credential.id`, `.kind`, `.owner`, `.name`, `sloppod.quota.why` (`reported` by a usage report, `failed_turn` for a turn that failed on the limit, or `reset` when the limit's end passed), `.resets_at` |
| `sloppod.quota.reset_used`: the owner used one of the resets of an account's limits it holds (`POST /credentials/{id}/resets/use`), about the account rather than a session | `sloppod.credential.id`, `.kind`, `.owner`, `.name`, `sloppod.quota.outcome` (`reset`, `already_redeemed`, `nothing_to_reset`, `no_credit` as the provider said, or `failed`), `.windows_reset` |
| `sloppod.credential.rejected`, `.accepted`: an account's provider came to refuse it (it needs signing in again), or took it again, about the account rather than a session; each once, as the change is kept (an alert on `.rejected` catches a login that stopped working) | `sloppod.credential.id`, `.kind`, `.owner`, `.name`, and on the event only `.reason` (what the provider said) |
| `sloppod.runtime.started`: the runtime started, about no session; the dashboards mark it as a deploy | `sloppod.replica.id` (new at each start, so each start is counted on its own), `sloppod.version` (when the build has one), `sloppod.prompt.session`, `.tools`, `.judge`, `.review` (the hashes of the texts it gives agents) |
| `sloppod.egress.denied`: a request from a session that the authorizer refused by its decision (a grant, a policy, a link the user sent); not one from a session that is stopped, parked or unknown, nor one answered 503 because the decision failed, nor one its policy refused as expected (Claude Code's own `GET /api/claude_code/settings`, which ADR 11 tolerates and which only the authorizer's debug log records) | `sloppod.egress.host`, `.method`, `.status`, and on the event only `.path` and `.reason` (what the agent was told) |
| `sloppod.tool.called`: a call to one of sloppod's own MCP tools (took: until it answered), with none of its arguments or answer | `sloppod.tool.name` (`other` for a name the session wasn't given), `.outcome` (`ok`; `error` when the tool answered with an error, which covers a refusal, a bad argument and a failure alike; `unlisted` for a tool the session hasn't; `no_session` when the session couldn't be read) |

A start also records the time each of its stages took in `sloppod.session.start.stage` (seconds), by `sloppod.start.stage`, `.by` (`runtime` for its own stages, `placing` to `turn_started`; `supervisor` for its parts of preparing the pod, such as `clone` and `tools`), `.kind`, and the session's owner, kind, agent and model.

The quota events are seen where the runtime already looks: a limit starting or ending when a report of it is kept, a reset when it passes, which the runtime wakes for to update the usage meters, and a window starting over before its reset when the report that shows it is kept.
A reset that passes while the runtime is down isn't recorded, nor is one of a window no report has told the runtime of; a limit nobody said the end of ends, as far as the runtime knows, when it tries the account again ([#252](https://github.com/bo0tzz/sloppod/issues/252)).

Postgres keeps proposals, reviews and sessions' searchable history already, and Postgres and the bucket the agents' raw transcripts; these aren't stored again.

Autopilot records each pass of its controller (every minute) for each run going, so a pacing decision can be checked afterwards against what happened: a `sloppod.autopilot.paced` event, about the run rather than a session, counted in `sloppod.events` by `sloppod.credential.id`, `.owner`, `sloppod.pace.waiting_for` and `sloppod.pace.rate_by`.
The runtime keeps only the last pace of each run, in memory; the events are the history.
Each carries, where it has them:

- the run: `sloppod.autopilot.run.id`, `.graph.id`, `.ends_at`;
- what it measured, `sloppod.pace.*`: `measured_at`, `used` and `resets_at` (the five-hour window), `limited`; `rate_by` (`spend`; `blend` for the run's spend leaning on its finished sessions' while under 30 minutes of slot time is measured; `finished` for the finished sessions' rate alone and `last` for the run's last rate by spend, with too little slot time or spend to measure; `slots` for the account's whole rise over the time the run's slots were held; or `none`); the fit, `fit.per_dollar`, `fit.baseline`, `fit.intervals`, `fit.hours`, `fit.dollars` and `fit.at`, when it was fitted; over the last 30 minutes, `spent` (dollars, the run's sessions), `slot_hours` and `per_slot` (dollars per slot-hour); `finished_per_slot` (dollars per slot-hour the finished sessions spent, of those with both counted, which `blend` and `finished` lean on); `others_spent` (dollars the account's other sessions spent over the last 5 hours); `held_hours` (how long the sessions it goes by held a slot on average), `need_from` (`run_spend`, `earlier_spend` or `slot_time`), and `spend_error` when reading the spend failed;
- the decision it acted on: `at`, `slots`, `taken`, `last_added`, `rate`, `others`, `need`, `target`, `last_window`, and `waiting` (why it started nothing, as the run's `pace` says it);
- what it did: `started` (`<session>:<item>` pairs, separated by `|`), `woken` (sessions), `ended` (it ended the run: its last window had nothing to start, or an aimed run was stuck for 12 hours), `waiting_on` when it had room and nothing it may start (`<item>:<owner|session>` pairs, separated by `|`; empty for a run until a time), `error` when the pass failed, a session it couldn't wake included; and, when it decided again after starting or waking one, `decisions`, `then_taken` and `then_waiting`;
- `waiting_for`, why it started nothing more, as a code: `none`, `slots_full`, `limited`, `add_every`, `unmeasured_most`, `room`, `last_window`, `unmeasurable` (no query API, or it failed), `nothing_ready` (room, but nothing it may start; `docs/api.md`, Autopilot), `draining`, `unpaced` (a run on an endpoint) or `failed`.

In VictoriaLogs, a run's passes are `_msg:="sloppod.autopilot.paced" "sloppod.autopilot.run.id":="<run>"`, e.g. piped to `| fields _time, sloppod.pace.rate, sloppod.pace.target, sloppod.pace.taken, sloppod.pace.waiting_for`.
How long they're kept is VictoriaLogs' retention (`-retentionPeriod`, 7 days by default).

With a `traces` URL, the runtime traces each turn too, also as `sloppod-runtime`.
A turn is a trace: a `sloppod.turn` span, ending with `sloppod.turn.end` (`ended`, `cancelled`, `limited`, `failed`, `disconnected`, `unsent`, or `stopped` for one still running when the runtime stopped), and under it `sloppod.prompt`, the agent working on the prompt.
Both carry the attributes of the session they're of, as the spans about a session do (below): `sloppod.session.kind`, `sloppod.agent`, `sloppod.model`, `sloppod.work_items` and the rest, read as the turn starts.
What the agent asks of the runtime meanwhile goes under that: `sloppod.proposal` for each proposal it makes, `sloppod.spawn` for each sub-session it starts, and `sloppod.inference` for each model request through `/inference`.
So does `sloppod.authz.check` for an egress check the authorizer refused or took 100 ms or more over, with `sloppod.egress.decision`, `.decided_by` and `server.address`, the host; a turn's hundreds of quick allowed ones would bury the rest, and are in `sloppod.authz.duration` instead.
So would the refusals that are expected, which are left out likewise unless slow: those a policy expects the agent to meet and get past (Claude Code's settings request, which `sloppod.egress.denied` leaves out too), and those of a session that can't act any more, such as a Codex reviewer retrying until its turn ends after its review is in and the session deleted.
Envoy spreads checks over the runtime's replicas, and only the one the session's agent is linked to knows its running turn: a check another replica answers is a trace of its own, found by its `sloppod.session.id`.
Each proposal's review rounds are `sloppod.review_round` spans under its `sloppod.proposal`, written once the round has its verdict.
A sub-session's turns, and a reviewer's, are traces of their own that link to the span they were started from.
A turn its agent was still running when the runtime restarted, handed the session to another replica or lost the agent's link goes on under a new `sloppod.turn`, with `sloppod.turn.resumed` `true`, from when the runtime took it over to its end; it links (`sloppod.link` `resumed`) to the `sloppod.prompt` span the turn was first sent under, whose turn ended `stopped` or `disconnected`.

The agent also works with no turn of the runtime's running: Claude Code starts on its own when a background task it ran ends, say.
Each such stretch is a `sloppod.agent.background` span, a trace of its own, from the first update of the agent's that shows work (a message, a thought, a tool call, a plan, a compaction) to the result that ends it.
It has the session's attributes, `sloppod.agent.background.end`, how it ended (`ended` with the agent's result, `turn` as a turn started, `disconnected` when the agent's link went, `handed_off` to another replica, `parked`, or `stopped` with the session or the runtime), and `sloppod.agent.background.origin`, what Claude Code says started it, when it says (`task-notification`, or `task-notification/<subkind>` for one that delivers a prompt such as a scheduled one).
One still open when the runtime stops is written `stopped` with only `sloppod.session.id`, as reading the rest takes a query it has no time for.
It links to the session's last turn on this replica, and to each of the agent's traces it saw on the agent's requests to the runtime meanwhile; an interaction that asks nothing of the runtime is found by `sloppod.session.id` and time.

What users do is traced too.
Each request to the API (`/api/v1/…`), to `/acp` and to the OAuth callback is a server span named by OTel's HTTP conventions, `<method> <route>`, with `http.request.method`, `http.route` (the route's template, such as `/api/v1/proposals/{id}/approve`, never the path itself), `http.response.status_code`, and `enduser.id`, the user, once the runtime knows who it is; a `5xx` is an error, with `error.type`.
Nothing else of a request goes on its span: no query string, body, header, cookie or token.
Probes, GitHub's webhook deliveries and the UI's own files aren't traced.
A request with a W3C `traceparent` header joins that trace; one without starts its own.
The web UI sends one on each REST call, a trace of its own, and one with each message it sends or edits; it exports no spans of its own.
A UI's connection on `/acp` is a `sloppod.acp.connection` span, written once it closes, linking to the request that opened it, with `enduser.id`, `sloppod.acp.connection.id` and `sloppod.acp.end`, why it ended: `closed` by the UI, `error`, `fell_behind`, `missed_updates` (it reconnects to read everything again) or `stepped_down` (the replica was stopping).
A turn links to what sent each message it takes (`sloppod.link` `prompt`), kept with the message while it waits: a `sloppod.acp.prompt` span, which the runtime writes as the message arrives, marking its receipt (it doesn't time what follows), under the `traceparent` the UI gave in the message's `_meta` and linking to the connection's span; or else the connection's span itself.
A session the user started links each of its turns to the request that started it.
Approving a proposal links the `sloppod.proposal.carry_out` span, which carries it out (opening the pull request, applying the work plan), to the approve request, since it outlives the request; its `sloppod.proposal.outcome` is the status it ended in (`executed`, or `failed` with an error status), `not_claimed` when it wasn't this replica's to carry out, or `error`.

What lasts longer than the runtime stays up between deploys is written as a span once it ends, from its start as the database has it, so a restart loses nothing and nothing is left half-open; until it ends, it isn't in the traces.
Each is the root of a trace of its own:

- `sloppod.autopilot.run`, from a run's start to its stop: `sloppod.autopilot.run.id`, `.graph.id`, `.owner`, `.target` (the item an aimed run is aimed at), `.ends_at`, `.released`, `.sessions` (how many it started or woke), `sloppod.credential.id`, and `sloppod.autopilot.end`, how it ended: `ended` at its time, `spent`, `stopped` by the owner, `done` or `dropped` (`docs/api.md`, Autopilot).
  Its events say when it added each session (`sloppod.autopilot.session`, with `sloppod.session.id`, `sloppod.work_item` and `sloppod.autopilot.woken`), told one to wrap up and saw it do so (`.told_to_wrap_up`, `.wrapped_up`), and when the owner asked it to stop (`.stop_requested`).
  Its context is worked out from the run's id, so the turns of each session it starts link to it while it goes.
- `sloppod.question`, from an `ask_user` to its answer or withdrawal, with `sloppod.question.end` (`answered`, `declined`, `cancelled` or `withdrawn`): how long the session waited on the user.
  `sloppod.highlight` likewise, from a highlight to the user seeing it or the agent taking it back (`sloppod.highlight.end`: `seen`, `retracted`), with `sloppod.highlight.id`.
- `sloppod.session.wait`, from a `wait_for` to the wait ending, with `sloppod.wait.id`, `sloppod.wait.end` (as `sloppod.wait.what` above), `sloppod.wait.events` (how many events it listened for), `sloppod.wait.check` (whether it had a check) and, for one an event ended, `sloppod.wait.event`.
- `sloppod.session.active`, a stretch the session's pod ran, from its start or wake to its park or stop: `sloppod.wake.why` (`started`, the wake's reason as `sloppod.session.woken` has it, or `runtime_restarted` for one running when this was first deployed), `sloppod.session.end` (`parked` or `stopped`), and for a park, `sloppod.park.why` and `sloppod.session.finished`, whether it parked as done by `finish_session`.
  A session's whole life, mostly parked, would read badly as one span, so each stretch is one; a pod the runtime places again after a restart stays in the stretch it was in.

A session's start or wake is timed too, to show where it spends its time: a `sloppod.session.start` span from it being asked for (the user's request to create it, or the runtime deciding to wake it) to its first turn being sent, or to its agent being ready when it has nothing to run.
It's kept in memory until then, so one under way when the runtime restarts is lost, and a runtime restart that finds the agent still running isn't one.
It has `sloppod.wake.why` (as `sloppod.session.active` has it), `sloppod.start.kind` (`new` or `wake`) and `sloppod.start.end` (`turn`, `ready`, `parked` or `stopped` before it was ready, `failed` when starting or waking it failed, with the error as the span's status, or `placed_again`), and a `sloppod.start.stage` child for each stage, named by its `sloppod.start.stage` attribute after what ends it: `placing` (the runtime got to placing its pod: for a new session, checking the request and writing its rows; for one resumed from the archive, removing what archiving left; a placement nothing asked for, like one after a runtime restart, starts here), `placed` (the runtime applied the placement: memini key, egress policy, Sandbox), `pod_created`, `scheduled` (including provisioning a new volume), `pod_ready_to_start` (volume attached and mounted, network set up; on clusters with the `PodReadyToStartContainers` condition), `container_started` (including pulling the image), `supervisor_linked`, `launch_sent`, `agent_started` (the supervisor preparing the pod), `agent_ready` (the agent's `initialize` and `session/new` or `session/load`) and `turn_started`.
Each runs from the end of the one before, so a stage whose end wasn't seen is counted in the next; the cluster's times are to the second.
The supervisor's parts of preparing the pod are children too, with `sloppod.start.by` `supervisor` rather than `runtime`: `files`, `transcript`, `clone` or `copy`, `checkout`, `tools` (`mise install`), `endpoints` (waiting for the agent's endpoints) and `spawn`.

These carry the attributes of the session they're about, as events do (`sloppod.session.id`, `.owner`, `.kind`, `sloppod.work_items`, …); a run's carry its own.

An agent's own traces join through its requests.
The runtime sends the prompt span's context as `_meta.traceparent` on `session/prompt`, where ACP reserves it, but Claude Code runs many turns in one process and only takes a parent from `TRACEPARENT` in its environment, at its start.
Instead, it's set to send its context on its MCP and model requests (`CLAUDE_CODE_PROPAGATE_TRACEPARENT`), and the runtime's prompt span links to each of the agent's traces it sees there, and its proposal, spawn and inference spans link to the agent's span that asked.
The authorizer reads it from each model request it allows or refuses (a request a `model-*` policy decides), so a turn that never calls sloppod's MCP links too; but only the replica the session's agent is linked to knows its running turn, so a model request another replica checks links nothing.
A turn missing its link is found in the agent's own traces by `sloppod.session.id`, which every span it exports carries, and the turn's time.
A model request through `/inference` goes on with the context of its `sloppod.inference` span in place of the agent's, so the spans of a LiteLLM with its [`otel` callback](https://docs.litellm.ai/docs/observability/opentelemetry_integration) land in the turn's trace.
LiteLLM records prompts and responses on its spans by default; set `OTEL_INSTRUMENTATION_GENAI_CAPTURE_MESSAGE_CONTENT=NO_CONTENT` to keep them out.

### Dashboards and alerts

The chart ships Grafana dashboards and alert rules for all of this ([#563](https://github.com/bo0tzz/sloppod/issues/563)), both off by default:

```yaml
telemetry:
  dashboards:
    enabled: true
    # The labels Grafana's dashboard sidecar looks for, and e.g. its folder annotation.
    labels: {grafana_dashboard: "1"}
    annotations: {grafana_folder: sloppod}
  alerts:
    enabled: true
    kind: VMRule
```

- **sloppod: Spend**: Claude Code's estimated cost (endpoint models priced from their tokens) and tokens by owner, model and session kind, the endpoint tokens with no price, the sessions that spent most, cost per merged pull request, each account's quota windows, sessions in a turn and refusals, where its weekly window is on course to be when it resets (at this week's pace and at the last day's, and when the last day's would run it out first), and each autopilot run's pace over time (rate, others, need, target, slots taken), with the checks that would have caught 2026-12-06's pacing defect (`docs/findings/2026-12-06-autopilot-pacing.md`): others projected to the reset beside what's left of the five-hour window, the passes waiting for room in each window beside the utilization the window ended at, and the fit's predicted rise of the window over each 30 minutes beside its actual rise, with their ratio over the range.
- **sloppod: Work**: cost, tokens and sessions by work item, next to its review rounds, checks and merges; one item followed by its id; the pull requests merged, with the session that proposed them; models compared on real work (cost per merge, share of proposals merged, review rounds per proposal, first rounds passed, sub-sessions' reviews passed, nudges per judged turn, and review findings by severity), by `sloppod.model` and session kind; a session's turns and the questions it asked the user (how long it waited on them) as traces; and autopilot runs that stopped.
- **sloppod: Health**: the turn-end judge's verdicts and nudges, the answers to them and the turns settled for silence, review rounds and findings and how each round number came out (passed, stalled), proposals made, decided and carried out and how long that took, pull requests' checks (passed, failed, flaky) and merges, and sessions parking, waking, restarting, waiting for room and growing their volumes, and the requests sessions were denied, by host; and sessions' egress: the authorizer's p50 and p99 and its checks per second by what decided them, and requests' p99 through the listeners beside the authorizer's and the upstream's, and by new or reused upstream connection; and calls to sloppod's own MCP tools (`sloppod.tool.called`) by outcome and by tool, with each tool's share of errors and how long it took; and sessions' starts and wakes by how they ended, the sessions whose starts failed and where, turns by how they ended, how long starts took to their first turn and where they spent it, stage by stage.

Each marks the quota events on its graphs as annotations, so spend and pacing can be read against them: an account's limit starting and ending (red), a session falling back to another account (orange), and, off by default since a five-hour window starts over often, windows resetting (blue; turn it on in the dashboard's annotation toggles).
They're read from the counts in `sloppod.events`, a minute at a time, with the account and window in the text.
Each also marks the runtime starting (purple), titled with its version and listing the prompts' hashes, so a change in what agents are told can be read as before and after.
Denied egress is a panel on the health dashboard, by host, rather than an annotation, since denials come in bursts.
On the Spend dashboard, "The runtime's own inference" is the utility session's cost by model, a day at a time (work items' cost estimates, the turn-end judge), which should stay small beside the work: before [#917](https://github.com/bo0tzz/sloppod/pull/917) the cost estimates alone cost about $10 a day.

Each is a ConfigMap for the sidecar, with data sources picked in the dashboard: a Prometheus one on VictoriaMetrics, a VictoriaLogs one (the `victoriametrics-logs-datasource` plugin) for the tables read from events, and a Jaeger one on VictoriaTraces (`http://victoria-traces.monitoring.svc:10428/select/jaeger`) for traces.
Each export, about once a minute, is labelled with the items linked to the session when it's sent, and a later link leaves earlier exports under their labels: an item linked later misses that session's spend from before, except what the first export after the link carries.
The Spend by work item panel counts each export once under its whole label, so a session linked to several items counts under all of them together (`a|b`), not under each, and one whose links changed over the range counts under each label it had; the panels for one selected item match any label containing it.
Work items' costs (ADR 37) don't depend on the labels: they count each linked session's whole spend, from before its link too, split evenly between the items it was ever linked to.
Cost is Claude Code's own estimate at API prices, sessions on a subscription included; Codex reports none.
Claude Code prices a model it doesn't know at Opus's rates, endpoint models too, so the dashboards count its cost for Claude models only (`sloppod.model!~"endpoint:.*"`), and price endpoint models from their tokens instead: `claude_code.token.usage` on an endpoint model times the runtime's `sloppod.endpoint.price` of that model and token type.
Every panel takes the prices as kept now (`@ now()`), as work items' costs do, so a timeline adds up to its range's total, and tokens from before a model's first price are priced too.
An endpoint model with no price is left out of the cost panels, not counted as free, and its tokens show in the Spend dashboard's Endpoint tokens with no price; set the model's `input_cost_per_token` and `output_cost_per_token` in LiteLLM for it to be priced.
Work items' costs (`docs/api.md`, "Work") are priced the same way; the idle-spend alert below still counts Claude models only.

The queries are MetricsQL on the names as sent (`sloppod.events{event.name="…"}`, `claude_code.cost.usage`), which is how VictoriaMetrics keeps OTLP metrics unless it's told otherwise: leave `-opentelemetry.usePrometheusNaming` and `-usePromCompatibleNaming` off.
Claude Code exports its counters as deltas (`OTEL_EXPORTER_OTLP_METRICS_TEMPORALITY_PREFERENCE=delta`, its default), which VictoriaMetrics (v1.132 or later) keeps as they come, so the dashboards add them up with `sum_over_time` over `sloppod.temporality="delta"`; don't turn on deduplication or downsampling for them, which loses points.
Each delta carries the labels stamped on it when it was sent.
Cumulative counters, as sessions exported before, came back as a new series whenever one of their labels changed (a deploy, a linked work item, another account), carrying their whole total, which `increase` counted again: the dashboards showed about two and a half times what was spent.
That data is left out; autopilot still reads it as cumulative.

The alert rules are a `VMRule` for the VictoriaMetrics operator, or with `kind: PrometheusRule` one for the Prometheus operator's CRD, which the VictoriaMetrics operator converts; either way vmalert evaluates them, the expressions being MetricsQL.
`alerts.labels` adds labels a vmalert's rule selector might want.
Their labels have plain names (`owner`, `session`, `window`), not the series' dotted ones:

| Alert | Fires when | Set by |
| --- | --- | --- |
| `SloppodQuotaNearlyUsed` | an account's window is at least this used, for 5 minutes | `alerts.quotaUsed` (0.9) |
| `SloppodQuotaWeekRunningOut` | for an hour, an account is on course to use up its weekly window at least this long before it resets, at both paces of the Spend dashboard's "Weekly quota at its reset, projected" (each above 1), going by when the day's pace runs out; it says how many hours early and where the day's pace ends the week | `alerts.weekRunningOut.before` (24h) |
| `SloppodSpendingWithoutCommits` | a work session or sub-session on a Claude model spent at least this much of Claude Code's estimated cost over the window without a commit | `alerts.idleSpend.dollars` (5), `.window` (2h) |
| `SloppodRuntimeInferenceSpend` | the runtime's own model calls for an owner (the utility session's, on Claude models) cost at least this much over the window, and more than this share of what that owner's work sessions and sub-sessions cost on Claude models over it (work on endpoint models isn't counted) | `alerts.runtimeInference.dollars` (5), `.share` (0.1), `.window` (1d) |
| `SloppodPodUnschedulable` | a session's pod has been unschedulable this long, from kube-state-metrics | `alerts.unschedulableFor` (15m) |
| `SloppodAuthorizerSilent` | a turn started (`sloppod.turns.last_started_at`) more than 5 seconds after the last request out the runtime saw (`sloppod.egress.last_seen_at`), on any replica, and none has been seen since, for this long | `alerts.authorizer.silentFor` (5m) |
| `SloppodAuthorizerUnreachable` | off by default: Envoy failed to ask the authorizer more than this many times in 5 minutes, from its `envoy_http_ext_authz_error`; needs Cilium's Envoy metrics scraped | `alerts.authorizer.envoyErrors.enabled`, `.above` (5) |
| `SloppodChecksFlaky` | this share of pull requests' checks passed only on retry over the window, once at least `min` settled | `alerts.flaky.share` (0.2), `.window` (1d), `.min` (5) |
| `SloppodReviewsStalling` | this share of review rounds over the window ended `stalled`, without a verdict, once at least `min` ended: proposals reach their owners unreviewed | `alerts.reviewStalls.share` (0.5), `.window` (2h), `.min` (5) |
| `SloppodAuthorizerSlow` | the egress authorizer's p99 over the window is above this, for as long | `alerts.authzSlow.seconds` (0.25), `.window` (10m) |

The two authorizer alerts are for an egress outage: when Envoy can't ask the authorizer, it refuses every request itself and the runtime never sees them, so nothing else shows it. Sessions get a `503` whose body says it's sloppod's authorizer that didn't answer, not the upstream (Envoy refuses with `502`, which the authorizer never uses, and the listener rewrites that). `SloppodAuthorizerSilent` relies on every turn's first request reaching the runtime, through the authorizer or, for an endpoint model, to `/inference`. It misses an outage in two cases. One is an outage that starts partway through a turn, after that turn's requests have been seen, when no turn starts after it: the agent's retries then fail without a sign until some session starts a turn. The other is an outage whose only new turns start within 5 seconds of the last request seen. `SloppodAuthorizerUnreachable`, from Envoy's own count, covers both, where Cilium's Envoy metrics are scraped.

## Exposing the UI

Put sloppod behind an authenticating proxy that logs users in and forwards their OIDC ID token; the runtime checks the token itself ([ADR 23](adr/0023-users-and-ownership.md)): its signature against the issuer's published keys (asymmetric algorithms only), its issuer, that its audience contains `auth.oidc.audience`, and its expiry, with 60 seconds of leeway.
The user is the claim `auth.oidc.userClaim` (`preferred_username` by default).
A request without a valid token is `401` with the check that failed ("expired", "audience mismatch"), which the runtime also logs at `info` with the values it expected; one whose key it can't fetch from the provider is `503`.
Users only see their own sessions and credentials.
With Envoy Gateway, an OIDC `SecurityPolicy` on the route to the runtime forwards the ID token and renews it before it lapses:

```yaml
apiVersion: gateway.envoyproxy.io/v1alpha1
kind: SecurityPolicy
metadata:
  name: sloppod
spec:
  targetRefs:
    - group: gateway.networking.k8s.io
      kind: HTTPRoute
      name: sloppod
  oidc:
    provider:
      issuer: https://id.example.com/realms/main
    clientID: sloppod
    clientSecret:
      name: sloppod-oidc
    redirectURL: https://sloppod.example.com/oauth2/callback
    refreshToken: true
    forwardIDToken:
      header: Authorization
```

```yaml
auth:
  oidc:
    issuer: https://id.example.com/realms/main
    audience: sloppod # the SecurityPolicy's clientID
```

On a gateway without `forwardIDToken`, pin the cookie names (`cookieNames.suffix: sloppod`) and set `auth.oidc.tokenCookie: IdToken-sloppod` instead.
The runtime finds the keys at `{issuer}/.well-known/openid-configuration` (or `auth.oidc.jwksUrl`), fetches them again for a key id it doesn't know (at most every 30 seconds) and every hour, and keeps using the ones it has while the provider is down; it starts without them, and only the user API answers `503` until they arrive.
`auth.oidc.issuer` without `audience`, or with `auth.defaultUser`, stops the runtime at startup.
With an issuer set, `X-Forwarded-User` counts for nothing, and requests the runtime sends on for sessions drop the token's header or cookie with the other forwarding headers.
A `401` in the UI reloads the page once, which takes the browser through the gateway's login.
`sloppodctl` sends `SLOPPOD_TOKEN` as `Bearer`.

Without an issuer, requests aren't authenticated, and the runtime says so at startup: they act as the user named in the `X-Forwarded-User` header (`auth.userHeader`), or as `auth.defaultUser`, which is for dev clusters (`dev/`).
The header lasts one more release, while deployments move over:

1. Upgrade.
   With no issuer set, nothing changes but the startup warning.
2. Add `forwardIDToken` to the `SecurityPolicy`, keeping its `jwt.claimToHeaders` for now, so requests carry both.
3. Set `auth.oidc.issuer` and `audience` (and `userClaim`, if the header came from another claim) and `helm upgrade`.
   If the UI shows your sessions, the names match; if it shows none, the claim gives another name than the header did (the runtime logs, once per name, a user it has no sessions or credentials for), and setting `userClaim` right brings them back; if it's `401`, the log says which check failed.
4. Remove `claimToHeaders`.

To get back in when the gateway is broken: first remove every other route to port 8080 (the `HTTPRoute`), since what follows makes every request that reaches the runtime you.
Then set `auth.oidc.issuer` empty and `auth.defaultUser` to your name, `helm upgrade`, and use `kubectl port-forward svc/sloppod`.
When it's fixed, set the issuer again and clear `auth.defaultUser` before the route goes back.

The UI needs WebSockets (`/acp`), whose upgrade is checked like any other request.
From a browser, only sloppod's own pages can write through the API or open `/acp`: a request's `Origin` must be the scheme and host it was made to, as the proxy passes them on (`X-Forwarded-Proto` and `X-Forwarded-Host`, or `http` and `Host` without a proxy), so another site's page can't use the proxy's cookie to act as the user.
Have the proxy set `X-Forwarded-Proto`, or HTTPS pages are refused.
Serve the UI from another origin only by adding it to `auth.allowedOrigins`.

The runtime serves the UI with a `Content-Security-Policy`: `default-src 'self'`, scripts only from itself and by hash (the page's inline scripts are hashed from the built `index.html` at startup, so there is no `'unsafe-inline'` for scripts), images only from itself and `data:`/`blob:`, `connect-src 'self'` (the `/acp` WebSocket), `form-action 'self'`, `frame-ancestors 'none'`, `base-uri 'self'` and `object-src 'none'`, and with previews on (`previews.domain`), `frame-src 'self' https://*.<domain>` for the pane beside the chat (ADR 34; `'self'` is for the Mermaid frame below); styles allow `'unsafe-inline'`, which the component library needs.
Markdown from agents and users is rendered as Markdown only: raw HTML shows as text, and an image that isn't inline (`data:`, `blob:`) is a link, not an image (even in the user's own message, and even on the runtime's origin; the policy would block another origin anyway, [ADR 11](adr/0011-enforcement-at-the-pod-boundary.md)).
On top of Markdown, fenced code with a language hint is highlighted (highlight.js), `$…$`, `$$…$$`, `\(…\)` and `\[…\]` are maths (KaTeX, with `trust` off) and `mermaid` fences are diagrams (Mermaid, `securityLevel: 'strict'`), each loaded from its own chunk on first use.
Mermaid draws into a document while it renders, before anything is sanitized, so it runs in a hidden frame whose own policy (`default-src 'none'`, its script from `'self'`, `img-src data:`) lets nothing a diagram contains, such as an image node or a style's `url()`, make a request, even to this site.
The diagram then shows as a `data:` image of its SVG, sanitized again, so it fits `img-src` and nothing in it can run, load or style the page; the sanitizer keeps only the highlighter's classes, and other classes and inline styles only on KaTeX's own spans.
A proxy in front must not replace or drop the header.

**GitHub's webhook** (`POST /webhooks/github`) is the one path that has to reach the runtime without a user: GitHub can't sign in.
The runtime authenticates it itself, taking only deliveries signed with a GitHub App's webhook secret (`X-Hub-Signature-256`) and each only once (`X-GitHub-Delivery`; one sent again gets `409`), and a delivery only makes it look at GitHub sooner: what it says isn't acted on.
A Forgejo's webhook (`POST /webhooks/forgejo`) is the same, signed with a Forgejo's webhook secret (`X-Forgejo-Signature`): with one added, give it a rule of its own on the same HTTPRoute, matching `{type: Exact, value: /webhooks/forgejo}` with `method: POST`.
With Envoy Gateway, give the path its own HTTPRoute that no `SecurityPolicy` targets, and have the OIDC one target sloppod's main HTTPRoute rather than the Gateway (a Gateway-wide policy covers every route on it):

```yaml
apiVersion: gateway.networking.k8s.io/v1
kind: HTTPRoute
metadata:
  name: sloppod-webhooks
  namespace: slop
spec:
  parentRefs:
    - name: gateway          # your Gateway
      namespace: gateway
  hostnames: [sloppod.example.com]
  rules:
    - matches:
        - path: {type: Exact, value: /webhooks/github}
          method: POST
      backendRefs:
        - name: sloppod
          port: 8080
```

For OAuth sign-ins (above), give `GET /oauth/client` the same treatment: add a rule to that HTTPRoute matching `{type: Exact, value: /oauth/client}` with `method: GET`.
It serves only sloppod's public client metadata document and acts as no user.

For published files ([ADR 34](adr/0034-reaching-what-a-session-serves.md), 2026-12-21), give `/public/` the same treatment: a rule matching `{type: PathPrefix, value: /public/}`, with no method (the runtime answers only `GET` and `HEAD` there).
Anyone with a link reads the file it publishes, without signing in: a link is a capability, and the runtime serves nothing else there.
To share links outside a UI that's only on an internal gateway, route `/public/` on another host, say on an external gateway, and set `publishUrl` to that host's `https` address, so the links the owner copies point there; unset, links are on `publicUrl`, or without it on the UI's own origin.
Setting `publishUrl` to a host of its own also lets published pages run their own inline scripts (charts, small tools), still in an opaque origin that can't read cookies or fetch anything ([ADR 34](adr/0034-reaching-what-a-session-serves.md), 2026-12-22): the runtime turns them on for requests whose `Host` is `publishUrl`'s, when that host name isn't `publicUrl`'s or one of `auth.allowedOrigins`', and keeps them off everywhere else, the UI's host included.
Such a script can still send what the page holds, or what its viewer types into it, by navigating away with it in the URL or over WebRTC, which browsers don't yet let the policy block.
This applies to existing links: once the upgraded runtime serves them, every live HTML or SVG publication on a publish host of its own runs its scripts, including those approved while scripts were off; revoke any you don't want to run scripts before upgrading.
Keep the original `Host` on that route (no hostname rewrite), and never set `publishUrl` to the UI's own host without `publicUrl`: the runtime can't tell that host is the UI's, and would run published pages' scripts beside it.
Each client address may make 120 requests a minute there, of each replica: have the gateway append the client's address to `X-Forwarded-For`, which the runtime reads (the last entry), or every request counts as the gateway's.
A published page's relative preview image URLs (`og:image` and the like) are made absolute under `publishUrl`, else `publicUrl`; with neither set, under the request's own `Host` and `X-Forwarded-Proto`, so a gateway that serves HTTPS without setting `X-Forwarded-Proto: https` gives link previews an `http` image URL.
`publishQuota` caps what one owner's published files' snapshots hold together (default `500Mi`).

Route only port 8080 (`http`), and 8082 (`previews`) for the preview hosts (below).
Port 8081 (`sessions`) serves the supervisor link and the MCP endpoint for session pods, which can reach nothing else on the runtime; port 9001 is Envoy's authorizer and its listeners' access log.
Port 8083 (`peers`) is the peer link between the runtime's replicas ([ADR 38](adr/0038-several-runtime-replicas.md)), mutual TLS from the runtime's CA: one replica forwards calls on a session another owns there, and follows the session's updates there for its UIs.
The chart's network policy enforces this inside the cluster.

## Previews

Previews let the user open what a session serves on a port, such as a dev server, from the session in the UI ([ADR 34](adr/0034-reaching-what-a-session-serves.md)).
They're off until `previews.domain` is set.
Each port gets a host of its own under that domain, `<first 12 hex digits of the session id>-<port>.<domain>`, e.g. `705ea9ba665f-5173.preview.sloppod.example`.
The runtime serves those hosts on the Service's `previews` port (8082), which the chart adds to the Service and the network policy (from `networkPolicy.httpFrom`, like `http`) when the domain is set.
It never serves the API or the UI there, nor preview content on 8080, whatever `Host` a request names.

```yaml
previews:
  domain: preview.sloppod.example
```

The domain must be under the UI's registrable domain (UI `sloppod.example`, previews `*.preview.sloppod.example`): the pane frames previews, and browsers that block third-party cookies would drop the preview's login otherwise.
What the deployer adds:

- **DNS:** a wildcard record, `*.preview.sloppod.example`, pointing at the gateway.
- **A certificate** for `*.preview.sloppod.example` on the gateway's listener for those hosts (with cert-manager, a DNS-01 issuer: HTTP-01 can't issue wildcards).
- **A route** for the wildcard hosts to the `previews` port, with WebSockets allowed (dev servers' hot reload), and **no** OIDC `SecurityPolicy` on it: the runtime logs the owner in on those hosts itself, with a one-time token the UI mints, and a host-only cookie.
  With Envoy Gateway, a Gateway-wide `SecurityPolicy` would cover this route too, so target the UI's HTTPRoute instead (as for the webhook above):

```yaml
apiVersion: gateway.networking.k8s.io/v1
kind: HTTPRoute
metadata:
  name: sloppod-previews
  namespace: slop
spec:
  parentRefs:
    - name: gateway          # your Gateway, with a listener for *.preview.sloppod.example
      namespace: gateway
  hostnames: ["*.preview.sloppod.example"]
  rules:
    - backendRefs:
        - name: sloppod
          port: 8082
```

- **The gateway's cookies stay host-only, with `__Host-` names.**
  Preview hosts are same-site with the UI.
  A cookie the gateway sets for a parent domain (`cookieDomain`) would reach preview hosts, and with them the app a session serves, so leave `cookieDomain` unset.
  A preview can also set a cookie for the shared parent domain, which the browser then sends to the UI, so it could plant one named like the gateway's and disrupt or fix the user's login.
  Browsers refuse a `__Host-` cookie that names a domain, so a prefixed name can't be planted from a sibling host.
  With Envoy Gateway, name the OIDC cookies that hold the login that way:

```yaml
  oidc:
    cookieNames:
      accessToken: __Host-AccessToken-sloppod
      idToken: __Host-IdToken-sloppod
      refreshToken: __Host-RefreshToken-sloppod
      oauthHmac: __Host-OauthHMAC-sloppod
      oauthExpires: __Host-OauthExpires-sloppod
```

Leave out `oauthNonce` and `codeVerifier`, so they keep Envoy Gateway's default names.
They can't be protected this way: Envoy sets them with `Path=/oauth2/callback`, and browsers drop a `__Host-` cookie whose path isn't `/`.
With the prefix on them, every login fails at the callback: Envoy answers `401` "OAuth flow failed" and logs "CSRF token validation failed".
They only carry the round trip to the provider, not the login itself.
A bad cookie name isn't caught when the `SecurityPolicy` is applied, only at the next login, so log in once after changing them.

On a gateway without `forwardIDToken`, `auth.oidc.tokenCookie` is then `__Host-IdToken-sloppod`.
Renaming the cookies logs everyone out once.

The web UI opens a port the agent showed, and a shown file that isn't a raster image, in a sandboxed pane beside the chat, from the preview host (the port's, or the session's files host, `<session>-files.<domain>`), and offers to open it in a new tab.
Each opening mints a one-time login (`POST /api/v1/sessions/{id}/previews`, to open within 30 seconds).
A Settings action to end logins comes with a later release; until then `DELETE /api/v1/previews/logins` ends all of a user's logins (`docs/api.md`).
The UI's policy allows framing preview hosts (`frame-src 'self' https://*.<domain>`).
Every preview response carries a `Content-Security-Policy` that keeps its fetches, loads and form posts on its own host, and lets only the UI frame it: a page that loads from a CDN breaks there until its assets are bundled.
A proxy in front must not replace or drop that header either.
The runtime refuses service workers on preview hosts.
A login lasts 12 hours; logging out of sloppod doesn't end it, and a WebSocket it opened closes when it expires or is ended.
Preview traffic counts as the session's activity for idle parking.
A parked session's port shows a page with a Wake button and never wakes the session by itself.
Every preview byte passes through the runtime.

## Checking it works

1. The runtime logs `sloppod runtime up`.
   It creates the `<release>-egress-ca` Secret and the `sloppod-egress` CiliumEnvoyConfig on first start.
2. In the UI, add a Claude account and a GitHub App under Settings, then start a session with a small first message that names a repository.
   Within a minute or two the session goes `starting` → `idle`/`working`.
   The first start of a repository with a `mise.toml` takes longer, while tools install into the session's volume.
3. If it stays `starting`, the session pod's log (the `session` container) shows the supervisor: link errors, clone or mise failures, and the agent's stderr.
4. Denied egress shows up in the runtime log as `deny` lines with the session, host and path.
