# sloppod

A runtime for coding-agent sessions on Kubernetes. The design lives in the ADRs (`docs/adr`, indexed in `README.md`), and the order of work in sloppod's work graph (`docs/practice.md`). Read the ADRs that cover what you're changing before changing it; if the change contradicts one, say so instead of silently diverging.

## Layout

- `crates/contracts`: extension-point traits ([ADR 7](docs/adr/0007-extension-points.md)). Built-in implementations register through these like a plugin would; the core never branches on which implementation it has.
- `crates/protocol`: wire types for the runtime API and the supervisor link.
- `crates/base`: the runtime's modules that need nothing of it, for the crates above it: the session proxy, paging, the vault, memini administration, questions, session pods and their placement, operator watches, ToolHive, the built-in capabilities, the credential kinds and the API's error type. `Reach::local` (for tests' servers on loopback) is behind the `test-util` feature, which the runtime's dev-dependency turns on.
- `crates/db`: the database layer: its queries (`db`) and migrations (`migrations`, with `MIGRATOR`), the sessions' histories as tools (`history`) and their semantic search (`semantic`), the session store (`store`) and tags (`tags`; their REST API stays in the runtime). Rows its tests and the runtime's start from (`test_util`) are behind the `test-util` feature, which the runtime's dev-dependency turns on.
- `crates/enforcer`: Cilium as the enforcer ([ADR 11](docs/adr/0011-enforcement-at-the-pod-boundary.md)) and the runtime's certificate authority (`tls`).
- `crates/github`: the GitHub App client (installation and user tokens, the API calls proposals and policies make) and how sloppod names things on GitHub (`names`: session branches, pull request links). Its fake GitHub for tests is behind the `test-util` feature, which the runtime's dev-dependency turns on.
- `crates/runtime`: the `sloppod` binary. API, ACP proxy, authorizer, and starting and stopping sessions.
- `crates/supervisor`: `sloppod-supervisor`, the session pod's entrypoint ([ADR 17](docs/adr/0017-in-pod-supervisor.md)).
- `crates/cli`: `sloppodctl`, a test client.
- `ui`: the web UI (SvelteKit SPA with @immich/ui), served by the runtime. `ui/mock` is a mock runtime for UI tests.
- `charts/sloppod`: the Helm chart. `Containerfile` builds both images (`--target runtime`, `--target session`).
- `docs/api.md` is the contract between the runtime and UIs; `docs/deploy.md` covers deploying.
- `docs/practice.md` is how we work with sloppod: priorities, talking to the user, running sub-sessions, proposals. Read it before taking on work.

## Working here

- Tools come from `mise.toml`. `mise run check` runs the format check, clippy and tests, the same as CI. Tests run against a throwaway Postgres (`dev/with-db.sh`); database tests use `#[sqlx::test]`, which gives each test a fresh migrated database. The tests of semantic search need pgvector in that Postgres and skip without it: `mise exec -- dev/pgvector.sh` builds it into mise's Postgres, and CI does that and sets `SLOPPOD_TEST_PGVECTOR=1`, which makes them fail instead of skip.
- New migrations in `crates/db/migrations` are named by UTC timestamp, `YYYYMMDDHHMMSS_name.sql` (what `sqlx migrate add` makes), not the next number: sessions work on parallel branches, and two of them taking the next number clash. The existing `0001`–`0075` keep their names (renaming an applied migration breaks deployments). sqlx applies every migration not yet recorded, in version order, so one merging after a newer timestamp still runs. A test next to `MIGRATOR` (`crates/db/src/db.rs`) fails on a shared version or a new one that isn't a timestamp.
- UI: `cd ui && npm ci`, then `npm run check` and `npm run test:e2e` (Playwright against the mock runtime); `mise run ui:check` runs all three. The tests tagged `@scroll` (scrolling and the unread bar) also run in Firefox in CI (`npm run test:e2e:firefox`; it needs the browser's system libraries, so a session pod can't run it).
- End-to-end on a local cluster, where docker and kind are available:
  1. `dev/up.sh` creates a kind cluster with Cilium, agent-sandbox and Postgres, plus the `sloppod-db` and `sloppod-master-key` Secrets.
  2. `dev/deploy.sh` builds both images, loads them and installs the chart.
  3. Port-forward `svc/sloppod` (e.g. to 18080) and drive it with `sloppodctl` (`cargo build -p sloppod-cli`; set `SLOPPOD_URL`) or the UI. Requests act as the user `dev`.
  4. Add a Claude account and a GitHub App under Settings, or with `sloppodctl add-credential` (see `docs/deploy.md`); they're stored in the database, not in Secrets.
  5. `dev/smoke.sh` runs the milestone checks; it pushes a `sloppod/<id>` branch to the repository and uses a few small model calls. Set the model to Haiku in Settings first to keep them cheap.
- `dev/e2e.sh` (`mise run dev:e2e`) runs the end-to-end tests after steps 1 and 2, with no accounts and no model calls (#477): it runs `dev/mock-model.js`, a scripted Anthropic Messages server, in the cluster as an endpoint, and drives a real session on it through answering, egress without a grant and with one it asked for (`request_grant`), a proposal, a sub-session's report, parking and waking, and a runtime restart mid-turn. It port-forwards the runtime itself (`SLOPPOD_E2E_PORT`, 18081). The mock follows the script in each message (`e2e:{"tools": [[name, input], ...], "say": "..."}:e2e`), so a new scenario is a new step in `e2e.sh`, not a change to the mock. CI's `images` job runs it on the images it built when `crates/`, `charts/`, `dev/` or the `Containerfile` change; a session pod can't run kind, so changes to it are tried through CI (`gh run view --log-failed`).
- Inside a sloppod session there's no container runtime, so stick to `mise run check` and the UI tests there. The UI tests need a browser first: `npx playwright install chromium` (its download can be slow). CI builds both images on pull requests, so that is where Containerfile changes get checked.
- Keep the docs in step with the code: a PR that changes behaviour described in an ADR, `docs/*.md` or this file updates them in the same PR. If a change contradicts an ADR, amend the ADR in the same PR (with a dated note under More Information) or say in the PR why it doesn't need to.
- ADRs are MADR style. Numbers are permanent and append-only; add new ones to the README index under the right group.
- Logic that more than one place needs is shared, not repeated, above all where it decides security: parsing request paths, building URLs from branch or repository names, minting and attaching credentials, identifying a session. A fix that reaches one copy and misses another is how the same bug comes back (#26 and #172 were one path traversal, fixed twice).
- Dependencies are kept current by Renovate (`renovate.json`): non-breaking updates merge themselves once CI passes (its `images` job builds both images and runs `dev/e2e.sh`, so that covers the Containerfile's pins and the dev cluster's too). Majors, the agent adapters, the memini plugin, kube-rs and tonic, `docker/login-action`, and the mise and gh-stack binaries (whose sha256 Renovate can't update) come as PRs to review. A new pinned version (a Containerfile `ARG`, a tool in a script) needs a matching `customManagers` entry, or Renovate won't see it.
- Only comment code for intent a reader couldn't infer.
